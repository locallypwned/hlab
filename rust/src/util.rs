//! subprocess + formatting helpers mirroring hlab's run()/need()/fmt_dur().

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Fail(pub String);
pub type R<T> = Result<T, Fail>;

impl From<String> for Fail {
    fn from(s: String) -> Fail {
        Fail(s)
    }
}

/// Run a command; never raises on non-zero rc.
/// Returns (rc, stdout, stderr) exactly like Python's subprocess.run(text=True).
pub fn run(cmd: &[&str], timeout_s: f64) -> (i32, String, String) {
    let mut c = Command::new(cmd[0]);
    c.args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                return (127, String::new(), format!("not found: {}", cmd[0]));
            }
            return (127, String::new(), format!("spawn failed: {}", e));
        }
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t1 = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = so.read_to_end(&mut v);
        v
    });
    let t2 = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = se.read_to_end(&mut v);
        v
    });

    let start = Instant::now();
    let limit = Duration::from_secs_f64(timeout_s);
    let mut timed_out = false;
    let mut status = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                status = Some(st);
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(400));
    }
    if status.is_none() && !timed_out {
        status = child.wait().ok();
    }
    let out = String::from_utf8_lossy(&t1.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&t2.join().unwrap_or_default()).into_owned();
    if timed_out {
        return (124, String::new(), format!("timeout: {}", cmd.join(" ")));
    }
    let rc = status.and_then(|st| st.code()).unwrap_or(-1);
    (rc, out, err)
}

/// Run and require success (hlab's need()).
pub fn need(cmd: &[&str], timeout_s: f64) -> R<String> {
    let (rc, out, err) = run(cmd, timeout_s);
    if rc != 0 {
        let src = if err.trim().is_empty() { out.trim() } else { err.trim() };
        let first = src.lines().next().unwrap_or("no output");
        return Err(Fail(format!(
            "{} failed (rc={}): {}",
            cmd.join(" "),
            rc,
            first
        )));
    }
    Ok(out)
}

/// shutil.which()
pub fn which(prog: &str) -> bool {
    let path = match std::env::var("PATH") {
        Ok(p) => p,
        Err(_) => return false,
    };
    for dir in path.split(':') {
        if dir.is_empty() {
            continue;
        }
        let full = std::path::Path::new(dir).join(prog);
        if let Ok(md) = std::fs::metadata(&full) {
            use std::os::unix::fs::PermissionsExt;
            if md.is_file() && md.permissions().mode() & 0o111 != 0 {
                return true;
            }
        }
    }
    false
}

/// Python's round(x, n) for the small n we use: exact decimal rounding,
/// ties to even, then the shortest round-tripping repr of the result.
pub fn py_round(x: f64, n: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{:.*}", n, x).parse::<f64>().unwrap_or(x)
}

/// hlab's fmt_dur: int(seconds), then dd/dh/dm.
pub fn fmt_dur(seconds: f64) -> String {
    let s = seconds as i64;
    let d = s.div_euclid(86400);
    let s = s.rem_euclid(86400);
    let h = s / 3600;
    let s = s % 3600;
    let m = s / 60;
    let s = s % 60;
    if d != 0 {
        format!("{}d {}h {}m", d, h, m)
    } else if h != 0 {
        format!("{}h {}m", h, m)
    } else {
        format!("{}m {}s", m, s)
    }
}

pub fn gib(nbytes: i64) -> f64 {
    nbytes as f64 / (1024.0f64 * 1024.0 * 1024.0)
}

/// hlab's _mib(): MiB below 1 GiB, else GiB with 2 places.
pub fn mib_str(nbytes: i64) -> String {
    let mib = nbytes as f64 / (1024.0f64 * 1024.0);
    if mib < 1024.0 {
        format!("{:.0} MiB", mib)
    } else {
        format!("{:.2} GiB", mib / 1024.0)
    }
}

/// Time since the unix epoch, like time.time().
pub fn now_unix() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(_) => 0.0,
    }
}

/// str.strip() for the whitespace Python's str.strip() removes.
pub fn strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace())
}
