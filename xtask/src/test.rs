use std::{
    collections::BTreeSet,
    error::Error,
    fmt,
    fs::{self, File},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct TestFailures(pub usize);
impl fmt::Display for TestFailures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} kernel tests failed", self.0)
    }
}
impl Error for TestFailures {}

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let inject_failure = args.iter().any(|arg| arg == "--inject-failure");
    let wall_clock = args.iter().any(|arg| arg == "--wall-clock");
    let options_args: Vec<_> = args
        .iter()
        .filter(|arg| !matches!(arg.as_str(), "--inject-failure" | "--wall-clock"))
        .cloned()
        .collect();
    // Validate remaining args: allow --release, --accel tcg|hvf, and --smp N.
    {
        let mut it = options_args.iter().map(String::as_str).peekable();
        while let Some(arg) = it.next() {
            match arg {
                "--release" | "tcg" | "hvf" => {}
                "--accel" | "--smp" => {
                    // consume the value token
                    let _ = it.next();
                }
                _ => {
                    return Err(
                        "test accepts only --release, --accel tcg|hvf, --smp N, --inject-failure and --wall-clock"
                            .into(),
                    );
                }
            }
        }
    }
    let mut options = crate::qemu::Options::parse(
        &[vec!["--accel".into(), "tcg".into()], options_args].concat(),
    )?;
    options.cmdline = if inject_failure {
        "log=debug ktest ktest-fail"
    } else {
        "log=debug ktest"
    }
    .into();
    crate::build(options.release)?;
    crate::image::prepare(options.release, &options.cmdline, options.profile)?;
    let log = format!(
        "target/ktest-{}-{}{}{}.log",
        options.accel,
        if options.release { "release" } else { "debug" },
        if inject_failure {
            "-injected-failure"
        } else {
            ""
        },
        if wall_clock && options.accel == "tcg" {
            "-wall-clock"
        } else {
            ""
        }
    );
    let mut command = crate::qemu::command(&options)?;
    if options.accel == "tcg" && !wall_clock {
        // Fixed virtual time keeps host scheduling pauses out of deadline
        // correctness tests. This mode does not measure hardware performance.
        // Ordinary run/GDB and HVF retain their normal clock behavior.
        command.args(["-icount", "shift=3,align=off,sleep=off"]);
        println!("TCG correctness clock: fixed instruction counting (8 ns/instruction)");
    }
    let status = run_child(command, Path::new(&log), Duration::from_secs(180));
    let output = protocol(&fs::read(&log)?)?;
    for line in output.lines() {
        println!("{line}");
    }
    println!("QEMU serial log: {log}");
    if !status?.success() {
        return Err("QEMU exited unsuccessfully".into());
    }
    let summary = parse(&output)?;
    if summary.failed != 0 {
        return Err(Box::new(TestFailures(summary.failed)));
    }
    Ok(())
}
pub(crate) struct ChildGuard(pub(crate) Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
fn run_child(
    mut command: Command,
    log: &Path,
    timeout: Duration,
) -> Result<ExitStatus, Box<dyn Error>> {
    let file = File::create(log)?;
    command
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    let mut child = ChildGuard(command.spawn()?);
    let start = Instant::now();
    loop {
        if let Some(status) = child.0.try_wait()? {
            return Ok(status);
        }
        if start.elapsed() >= timeout {
            return Err(format!("QEMU timed out after {} seconds", timeout.as_secs_f64()).into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}
// Firmware and launcher stderr (notably WSL's UTF-16 diagnostics) share
// the serial log. Decode only protocol records, without lossy substitution.
fn protocol(bytes: &[u8]) -> Result<String, std::str::Utf8Error> {
    let mut records = String::new();
    for line in bytes.split(|&b| b == b'\n') {
        if line.starts_with(b"KTEST ") {
            records.push_str(std::str::from_utf8(line)?);
            records.push('\n');
        }
    }
    Ok(records)
}

#[derive(Debug, PartialEq, Eq)]
struct Summary {
    passed: usize,
    failed: usize,
}
fn parse(log: &str) -> Result<Summary, Box<dyn Error>> {
    let mut seen = BTreeSet::new();
    let mut active = None;
    let (mut passed, mut failed) = (0usize, 0usize);
    let mut summary = None;
    for line in log.lines().filter(|line| line.starts_with("KTEST ")) {
        if summary.is_some() {
            return Err("test protocol continued after summary".into());
        }
        if let Some(name) = line.strip_prefix("KTEST BEGIN ") {
            if name.is_empty()
                || name.contains(char::is_whitespace)
                || active.is_some()
                || !seen.insert(name)
            {
                return Err("invalid or duplicate test begin".into());
            }
            active = Some(name);
        } else if let Some(name) = line.strip_prefix("KTEST PASS ") {
            if active.take() != Some(name) {
                return Err("test pass without matching begin".into());
            }
            passed += 1;
        } else if let Some(result) = line.strip_prefix("KTEST FAIL ") {
            let (name, _) = result.split_once(": ").ok_or("malformed test failure")?;
            if active.take() != Some(name) {
                return Err("test fail without matching begin".into());
            }
            failed += 1;
        } else if let Some(result) = line.strip_prefix("KTEST SUMMARY ") {
            let fields: Vec<_> = result.split_whitespace().collect();
            if fields.len() != 2 || active.is_some() || passed + failed == 0 {
                return Err("incomplete test summary".into());
            }
            let reported = Summary {
                passed: fields[0]
                    .strip_prefix("passed=")
                    .ok_or("missing passed count")?
                    .parse()?,
                failed: fields[1]
                    .strip_prefix("failed=")
                    .ok_or("missing failed count")?
                    .parse()?,
            };
            if reported != (Summary { passed, failed }) {
                return Err("test summary disagrees with results".into());
            }
            summary = Some(reported);
        } else {
            return Err("unknown test protocol record".into());
        }
    }
    summary.ok_or_else(|| "QEMU exited without a complete test summary".into())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary_noise_does_not_hide_failures_or_corrupt_records() {
        let log = b"\xff\xfew\0s\0l\0\nKTEST BEGIN a\r\nKTEST FAIL a: boom\r\nKTEST SUMMARY passed=0 failed=1\n";
        assert_eq!(parse(&protocol(log).unwrap()).unwrap().failed, 1);
        assert!(protocol(b"KTEST PASS \xff\n").is_err());
    }
    #[test]
    fn rejects_false_success_from_incomplete_or_inconsistent_logs() {
        let good = "firmware noise\nKTEST BEGIN a\nKTEST PASS a\nKTEST SUMMARY passed=1 failed=0\n";
        assert_eq!(
            parse(good).unwrap(),
            Summary {
                passed: 1,
                failed: 0
            }
        );
        for log in [
            "",
            "KTEST SUMMARY passed=0 failed=0\n",
            "KTEST PASS a\nKTEST SUMMARY passed=1 failed=0\n",
            "KTEST BEGIN a\nKTEST PASS b\nKTEST SUMMARY passed=1 failed=0\n",
            "KTEST BEGIN a\nKTEST PASS a\nKTEST SUMMARY passed=2 failed=0\n",
            "KTEST BEGIN a\nKTEST FAIL a: boom\nKTEST SUMMARY passed=1 failed=0\n",
        ] {
            assert!(parse(log).is_err(), "accepted {log:?}");
        }
        assert!(parse(&(good.to_string() + "KTEST PASS a\n")).is_err());
        let failure = "KTEST BEGIN a\nKTEST FAIL a: expected failure\nKTEST BEGIN b\nKTEST PASS b\nKTEST SUMMARY passed=1 failed=1\n";
        assert_eq!(
            parse(failure).unwrap(),
            Summary {
                passed: 1,
                failed: 1
            }
        );
    }
    #[test]
    #[cfg(unix)]
    fn times_out_and_reaps_a_hung_child() {
        let path =
            std::env::temp_dir().join(format!("axon-xtask-timeout-{}.log", std::process::id()));
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 30"]);
        let start = Instant::now();
        let result = run_child(command, &path, Duration::from_millis(50));
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(2));
        fs::remove_file(path).unwrap();
    }
}
