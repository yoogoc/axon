use std::io::{self, BufRead};

pub fn run(release: bool) -> Result<(), Box<dyn std::error::Error>> {
    let profile = if release { "release" } else { "debug" };
    let path = format!("target/{}/{profile}/axon-kernel", super::TARGET);
    let loader = addr2line::Loader::new(&path).map_err(|e| e.to_string())?;
    for line in io::stdin().lock().lines() {
        let line = line?;
        println!("{line}");
        if let Some(address) = return_address(&line) {
            // A saved LR points after the call. Attribute it to the call site.
            let mut frames = loader.find_frames(address.saturating_sub(4))?;
            while let Some(frame) = frames.next()? {
                let name = frame
                    .function
                    .as_ref()
                    .and_then(|f| f.demangle().ok())
                    .map(|n| n.into_owned())
                    .unwrap_or_else(|| "??".into());
                let (file, line) = frame
                    .location
                    .map(|l| (l.file.unwrap_or("??"), l.line.unwrap_or(0)))
                    .unwrap_or(("??", 0));
                println!("      {name} {file}:{line}");
            }
        }
    }
    Ok(())
}

fn return_address(line: &str) -> Option<u64> {
    let mut fields = line.split_whitespace();
    let frame = fields.next()?.strip_prefix('#')?;
    frame.parse::<u8>().ok()?;
    let address = fields.next()?.strip_prefix("0x")?;
    u64::from_str_radix(address, 16).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_symbolizes_backtrace_records() {
        assert_eq!(
            super::return_address("  #01 0xffffffff80000048"),
            Some(0xffffffff80000048)
        );
        assert_eq!(super::return_address("FAR_EL1=0xdeadbeef"), None);
        assert_eq!(super::return_address("#x 0xabcd"), None);
    }
}
