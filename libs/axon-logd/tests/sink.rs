use axon_axi::{Message, dynamic::Error as WireError};
use axon_journald::volume::MAX_PAYLOAD;
use axon_logd::{
    Level, Logger, Record,
    sink::{
        Backend, Error, MAX_FIELDS, MAX_KEY_BYTES, MAX_MESSAGE_BYTES, MAX_TARGET_BYTES,
        MAX_VALUE_BYTES, Sink, wire,
    },
};
use std::{
    pin::pin,
    task::{Context, Poll, Waker},
};

fn ready<F: Future>(future: F) -> F::Output {
    let Poll::Ready(result) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("log dispatch blocked");
    };
    result
}

#[derive(Default)]
struct Output {
    ticks: u64,
    console: Vec<Record>,
    journal: Vec<Vec<u8>>,
    fail_clock: bool,
    fail_journal: bool,
}

impl Backend for Output {
    type Error = &'static str;

    fn now(&mut self) -> Result<u64, Self::Error> {
        self.ticks += 1;
        if self.fail_clock {
            Err("clock")
        } else {
            Ok(100 + self.ticks)
        }
    }

    fn emit(&mut self, record: &Record, payload: &[u8]) -> Result<(), Self::Error> {
        self.console.push(record.clone());
        if self.fail_journal {
            return Err("full");
        }
        self.journal.push(payload.to_vec());
        Ok(())
    }
}

fn sample() -> wire::Record {
    wire::Record {
        level: wire::Level::Info,
        target: "driver::net".into(),
        message: "link up – 1 Gbit/s".into(),
        fields: [
            ("port".into(), "2".into()),
            ("dev.name".into(), "eth0".into()),
        ]
        .into(),
    }
}

const ID: u32 = wire::PROTOCOL_ID as u32;

fn write(server: &Sink<'_, Output>, record: wire::Record) -> Result<u64, Error<&'static str>> {
    let body = wire::WriteRequest { record }.encode().unwrap();
    let reply = ready(wire::dispatch(server, ID, 0, &body)).unwrap();
    wire::WriteResponse::decode(&reply).unwrap();
    server.take_result().unwrap()
}

#[test]
fn generated_dispatch_shares_history_and_fans_out_the_same_record() {
    let mut logger = Logger::new(2);
    logger.append(1, Level::Info, "boot", "start");
    let mut output = Output::default();
    let levels = [
        (wire::Level::Trace, Level::Trace),
        (wire::Level::Debug, Level::Debug),
        (wire::Level::Info, Level::Info),
        (wire::Level::Warn, Level::Warn),
        (wire::Level::Error, Level::Error),
    ];
    let server = Sink::new(&mut logger, &mut output);
    for (i, (level, _)) in levels.iter().enumerate() {
        let record = wire::Record {
            level: level.clone(),
            ..sample()
        };
        assert_eq!(write(&server, record), Ok(i as u64 + 1));
    }
    assert_eq!(logger.records(), &output.console[3..]);
    assert_eq!(output.journal.len(), levels.len());
    for (i, (level, local)) in levels.into_iter().enumerate() {
        let saved = &output.console[i];
        let original = wire::Record { level, ..sample() };
        assert_eq!(saved.sequence, i as u64 + 1);
        assert_eq!(saved.timestamp, 101 + i as u64);
        assert_eq!(saved.level, local);
        assert_eq!(saved.target, original.target);
        assert_eq!(saved.message, original.message);
        assert_eq!(saved.fields, original.fields);
        assert_eq!(wire::Record::decode(&output.journal[i]).unwrap(), original);
    }
}

#[test]
fn recovery_revalidates_log_payload_even_with_well_formed_wire_bytes() {
    use axon_logd::sink::decode_payload;
    let original = sample();
    let bytes = original.encode().unwrap();
    assert_eq!(decode_payload(&bytes), Some(original));
    assert_eq!(decode_payload(&bytes[..bytes.len() - 1]), None);
    let forged = wire::Record {
        message: "\n[Info] forged".into(),
        ..sample()
    };
    assert_eq!(decode_payload(&forged.encode().unwrap()), None);
    assert_eq!(decode_payload(&[0; MAX_PAYLOAD + 1]), None);
}

#[test]
fn invalid_records_do_not_sample_time_evict_or_route() {
    let mut logger = Logger::new(1);
    logger.append(1, Level::Info, "boot", "start");
    let mut output = Output::default();
    let server = Sink::new(&mut logger, &mut output);
    let reject = |record| assert_eq!(write(&server, record), Err(Error::InvalidRecord));
    for target in [
        "",
        "bad name",
        "\x1b[31m",
        &"t".repeat(MAX_TARGET_BYTES + 1),
    ] {
        reject(wire::Record {
            target: target.into(),
            ..sample()
        });
    }
    for message in [
        "line\nbreak",
        "\0",
        "\u{2028}",
        &"é".repeat(MAX_MESSAGE_BYTES / 2 + 1),
    ] {
        reject(wire::Record {
            message: message.into(),
            ..sample()
        });
    }
    for (key, value) in [
        ("", "x"),
        ("a=b", "x"),
        ("a", "\r"),
        (&"k".repeat(MAX_KEY_BYTES + 1), "x"),
        ("a", &"v".repeat(MAX_VALUE_BYTES + 1)),
    ] {
        reject(wire::Record {
            fields: [(key.into(), value.into())].into(),
            ..sample()
        });
    }
    reject(wire::Record {
        fields: (0..=MAX_FIELDS)
            .map(|i| (i.to_string(), String::new()))
            .collect(),
        ..sample()
    });
    reject(wire::Record {
        message: String::new(),
        fields: Default::default(),
        ..sample()
    });
    assert_eq!(output.ticks, 0);
    assert!(output.console.is_empty() && output.journal.is_empty());
    assert_eq!(logger.records()[0].message, "start");
    logger.append(2, Level::Info, "boot", "done");
    assert_eq!(logger.records()[0].sequence, 1);
}

#[test]
fn accepts_inclusive_limits_but_counts_aligned_map_and_string_tails() {
    let mut logger = Logger::new(2);
    let mut output = Output::default();
    let server = Sink::new(&mut logger, &mut output);
    let fields_only = wire::Record {
        message: String::new(),
        fields: (0..MAX_FIELDS)
            .map(|i| (i.to_string(), String::new()))
            .collect(),
        ..sample()
    };
    assert_eq!(write(&server, fields_only), Ok(0));
    let mut record = wire::Record {
        target: "t".repeat(MAX_TARGET_BYTES),
        message: "x".repeat(MAX_MESSAGE_BYTES),
        fields: [("k".repeat(MAX_KEY_BYTES), "v".repeat(64))].into(),
        ..sample()
    };
    assert_eq!(record.encode().unwrap().len(), MAX_PAYLOAD / 8 * 8);
    assert_eq!(write(&server, record.clone()), Ok(1));
    record.fields.values_mut().next().unwrap().push('v');
    assert_eq!(write(&server, record), Err(Error::InvalidRecord));
    let max_value = wire::Record {
        fields: [("key".into(), "x".repeat(MAX_VALUE_BYTES))].into(),
        ..sample()
    };
    assert_eq!(write(&server, max_value), Ok(2));
    assert_eq!(output.ticks, 3);
    assert_eq!(output.journal.len(), 3);
}

#[test]
fn wire_errors_bypass_sink() {
    let mut logger = Logger::new(1);
    let mut output = Output::default();
    let server = Sink::new(&mut logger, &mut output);
    let mut body = wire::WriteRequest { record: sample() }.encode().unwrap();
    assert_eq!(
        ready(wire::dispatch(&server, ID ^ 1, 0, &body)),
        Err(WireError::UnknownProtocol)
    );
    assert_eq!(
        ready(wire::dispatch(&server, ID, 1, &body)),
        Err(WireError::UnknownMethod)
    );
    assert_eq!(
        ready(wire::dispatch(&server, ID, 0, &body[..4])),
        Err(WireError::InvalidWire)
    );
    body[0] = 5; // No such Level.
    assert_eq!(
        ready(wire::dispatch(&server, ID, 0, &body)),
        Err(WireError::InvalidWire)
    );
    assert_eq!(server.take_result(), None);
    assert_eq!(output.ticks, 0);
    assert!(logger.is_empty());
}

#[test]
fn disabled_and_clock_failure_drop_before_append_but_output_failure_keeps_history() {
    let mut output = Output::default();
    assert_eq!(
        write(&Sink::new(&mut Logger::new(0), &mut output), sample()),
        Err(Error::Disabled)
    );
    assert_eq!(output.ticks, 0);
    let mut logger = Logger::new(1);
    output.fail_clock = true;
    assert_eq!(
        write(&Sink::new(&mut logger, &mut output), sample()),
        Err(Error::Clock("clock"))
    );
    assert!(logger.is_empty() && output.console.is_empty());
    output.fail_clock = false;
    output.fail_journal = true;
    assert_eq!(
        write(&Sink::new(&mut logger, &mut output), sample()),
        Err(Error::Output("full"))
    );
    assert_eq!(logger.records()[0].sequence, 0);
    assert_eq!(logger.records(), output.console);
    assert!(output.journal.is_empty());
}
