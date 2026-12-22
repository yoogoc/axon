//! Only ash can submit a patch. Its single service loop gates admission to
//! fs and net until both the new configuration and journal are committed.
use crate::services::Services;
use axon_abi::Status;
use axon_journald::volume::{Error as Io, Record};
use axon_realmd::{
    Error,
    events::durable::{DISK_ROOT, DURABLE_EVENT, decode_event, recover},
    patch::{APPLY, PATCH_LEN, PatchFile, REVERT},
};
use core::fmt::{self, Write};

impl Services {
    pub fn replay_patches(
        &mut self,
        startup: axon_realmd::builtin::Overrides,
    ) -> Result<(), Status> {
        let layers = recover(&mut self.journal.borrow_mut()).map_err(|_| Status::BAD_STATE)?;
        // Do not launch superseded providers or run historical side effects.
        let view = startup.resolve(layers.effective());
        self.startup = startup;
        if view.net.is_some() {
            self.replace_net()?;
        }
        if view.fs_counter {
            self.counter.set(true).map_err(|_| Status::BAD_STATE)?;
        }
        self.patches = layers;
        Ok(())
    }

    fn update(&mut self, args: &str) -> Result<u64, &'static str> {
        let scope = self
            .scope_info()
            .map_err(|_| "scope unavailable")?
            .koid
            .as_raw();
        // SAFETY: no pointer arguments.
        let time = unsafe { axon_sys::clock_get() }
            .map_err(|_| "clock unavailable")?
            .0;
        let old = self.startup.resolve(self.patches.effective());
        let change = if let Some(path) = args.strip_prefix("apply ") {
            let mut bytes = [0; PATCH_LEN + 1];
            let len = self
                .files
                .read_file(path.trim(), 0, &mut bytes)
                .map_err(|_| "cannot read patch")?;
            self.patches.apply(&bytes[..len]).map_err(|e| match e {
                axon_realmd::patch::Error::Duplicate => "already applied",
                _ => "invalid patch",
            })?
        } else if let Some(id) = args.strip_prefix("revert ") {
            let id = id.trim().parse().map_err(|_| "invalid id")?;
            self.patches.revert(id).map_err(|_| "not active")?
        } else {
            return Err("usage: patch apply <file> | patch revert <id> | patch ls");
        };
        let next = self.startup.resolve(change.next());
        let (kind, bytes) = change.record();
        let id = PatchFile::decode(&bytes).unwrap().id;
        let replacement = if next.net != old.net {
            Some(
                self.network
                    .as_ref()
                    .ok_or("net unavailable")?
                    .prepare_replacement(),
            )
        } else {
            None
        };
        let attach = next.fs_counter && !self.counter.active();
        if attach {
            self.counter
                .set(true)
                .map_err(|_| "cannot attach interceptor")?;
        }
        // Start an added process before persisting, but defer destroying a
        // removed one until success so an abort preserves the old count.
        let persist = || {
            self.journal
                .borrow_mut()
                .append(Record {
                    time,
                    realm: DISK_ROOT,
                    scope,
                    kind,
                    payload: &bytes,
                })
                .map(|_| ())
                .map_err(|_| Error::Persistence)
        };
        let outcome = if replacement.is_some() {
            self.realm.replace_transactional("net", persist)
        } else {
            persist()
        };
        if let Err(error) = outcome {
            if attach {
                self.counter.set(false).expect("abort staged interceptor");
            }
            return Err(if error == Error::Persistence {
                "journal write failed"
            } else {
                "net replacement failed"
            });
        }
        if let Some(socket) = replacement {
            self.network.as_mut().unwrap().commit_replacement(socket);
        }
        if !next.fs_counter {
            self.counter.set(false).expect("detach interceptor");
        }
        change.commit();
        Ok(id)
    }

    pub fn patch(&mut self, args: &str) -> fmt::Result {
        if args == "ls" {
            self.console.write_str("active=[")?;
            for (i, id) in self.patches.ids().enumerate() {
                if i != 0 {
                    self.console.write_char(',')?;
                }
                write!(self.console, "{id}")?;
            }
            let runtime = self.patches.effective();
            let view = self.startup.resolve(runtime);
            write!(self.console, "] fs_counter={} net=", view.fs_counter)?;
            if self.startup.replace_net {
                self.console.write_str("startup")?;
            } else {
                write!(self.console, "{:?}", runtime.net)?;
            }
            if let Some(on) = self.startup.fs_counter {
                write!(self.console, " startup.fs_counter={on}")?;
            }
            return self.console.write_str("\r\n");
        }
        match self.update(args) {
            Ok(id) => write!(self.console, "patch committed id={id}\r\n"),
            Err(reason) => write!(self.console, "patch: {reason}\r\n"),
        }
    }

    pub fn show_journal(&mut self, args: &str) -> fmt::Result {
        let out = &mut self.console;
        let show = |seq, record: Record<'_>| {
            let op = match record.kind {
                axon_realmd::journal::LOG => {
                    let log = axon_realmd::journal::decode_log(record)?;
                    return write!(
                        out,
                        "seq={seq} log {:?} {}: {:?} {:?} time={} realm={} scope={}\r\n",
                        log.level,
                        log.target,
                        log.message,
                        log.fields,
                        record.time,
                        record.realm,
                        record.scope
                    )
                    .map_err(|_| Io::Io);
                }
                DURABLE_EVENT => {
                    let event = decode_event(record)?;
                    return write!(
                        out,
                        "seq={seq} event name={} bytes={} time={} realm={} scope={}\r\n",
                        event.name,
                        event.payload.0.len(),
                        record.time,
                        record.realm,
                        record.scope
                    )
                    .map_err(|_| Io::Io);
                }
                APPLY if record.realm == DISK_ROOT => "apply",
                REVERT if record.realm == DISK_ROOT => "revert",
                _ => return Err(Io::Corrupt),
            };
            let patch = PatchFile::decode(record.payload).map_err(|_| Io::Corrupt)?;
            write!(
                out,
                "seq={seq} {op} id={} time={} realm={} scope={}\r\n",
                patch.id, record.time, record.realm, record.scope
            )
            .map_err(|_| Io::Io)
        };
        let mut journal = self.journal.borrow_mut();
        let result = match args {
            "tail" => journal.tail(16, show),
            "query apply" => journal.query(0, 32, Some(APPLY), show),
            "query revert" => journal.query(0, 32, Some(REVERT), show),
            "query event" => journal.query(0, 32, Some(DURABLE_EVENT), show),
            "query log" => journal.query(0, 32, Some(axon_realmd::journal::LOG), show),
            _ => {
                return out
                    .write_str("usage: journal tail | journal query apply|revert|event|log\r\n");
            }
        };
        if let Err(e) = result {
            write!(out, "journal: {e:?}\r\n")?;
        }
        Ok(())
    }
}
