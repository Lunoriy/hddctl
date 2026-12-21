use std::io;

#[cfg(feature = "test-faults")]
mod imp {
    use std::env;
    use std::io;
    use std::sync::{Mutex, OnceLock};

    struct Rule {
        op: String,
        errno: i32,
        period: u64,
        calls: u64,
    }

    fn errno(name: &str) -> Option<i32> {
        let upper = name.trim().to_ascii_uppercase();
        if let Ok(code) = upper.parse::<i32>() {
            return (code > 0).then_some(code);
        }
        Some(match upper.as_str() {
            "EIO" | "EXIO" => libc::EIO,
            "ENOSPC" => libc::ENOSPC,
            "EBADMSG" => libc::EBADMSG,
            "EROFS" => libc::EROFS,
            "EACCES" => libc::EACCES,
            "ENOENT" => libc::ENOENT,
            "ENODEV" => libc::ENODEV,
            "ENOTCONN" => libc::ENOTCONN,
            "EXDEV" => libc::EXDEV,
            "EINVAL" => libc::EINVAL,
            _ => return None,
        })
    }

    fn parse(spec: &str) -> Vec<Rule> {
        let mut rules = Vec::new();
        for item in spec.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let mut parts = item.split(':');
            let Some(op) = parts.next().map(str::trim).filter(|op| !op.is_empty()) else {
                continue;
            };
            let Some(errno) = parts.next().and_then(errno) else {
                eprintln!("hddctl fault: ignoring invalid entry {item:?}");
                continue;
            };
            let period = match parts.next() {
                None => 1,
                Some(rate) => match rate.trim().parse::<f64>() {
                    Ok(rate) if rate > 0.0 && rate <= 1.0 => {
                        ((1.0 / rate).round() as u64).max(1)
                    }
                    _ => {
                        eprintln!("hddctl fault: ignoring invalid rate in {item:?}");
                        continue;
                    }
                },
            };
            if parts.next().is_some() {
                eprintln!("hddctl fault: ignoring invalid entry {item:?}");
                continue;
            }
            rules.push(Rule {
                op: op.to_ascii_lowercase(),
                errno,
                period,
                calls: 0,
            });
        }
        rules
    }

    pub(super) fn check(op: &str) -> io::Result<()> {
        static RULES: OnceLock<Mutex<Vec<Rule>>> = OnceLock::new();
        let rules = RULES.get_or_init(|| {
            let spec = env::var("HDDCTL_FAULT").unwrap_or_default();
            Mutex::new(parse(&spec))
        });
        let mut rules = rules.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for rule in rules.iter_mut().filter(|rule| rule.op == op) {
            rule.calls = rule.calls.wrapping_add(1);
            if rule.calls % rule.period == 0 {
                return Err(io::Error::from_raw_os_error(rule.errno));
            }
        }
        Ok(())
    }

    pub(super) fn active() -> bool {
        env::var("HDDCTL_FAULT").is_ok_and(|spec| !spec.trim().is_empty())
    }
}

#[cfg(not(feature = "test-faults"))]
mod imp {
    pub(super) fn check(_op: &str) -> std::io::Result<()> {
        Ok(())
    }

    pub(super) fn active() -> bool {
        false
    }
}

/// Test-only deterministic fault hook. In normal builds this is an inlined no-op.
pub(crate) fn check(op: &str) -> io::Result<()> {
    imp::check(op)
}

pub(crate) fn active() -> bool {
    imp::active()
}
