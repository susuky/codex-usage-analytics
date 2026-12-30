use std::{
    io::{Read, Write},
    process::{ChildStdout, Command, ExitStatus, Output, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
mod windows;

pub struct StreamOutput<T> {
    pub status: ExitStatus,
    pub stdout: T,
    pub stderr: Vec<u8>,
}

// Consume stdout as it arrives: a full scan must not buffer an entire machine's
// history. Stdin, stdout and stderr are concurrent; errors/deadlines reap SSH.
pub fn bounded_stream<T: Send, F>(command: &mut Command, input: Vec<u8>, timeout: Duration, consume: F) -> Result<StreamOutput<T>, String>
where F: FnOnce(ChildStdout) -> Result<T, String> + Send,
{
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    let (mut child, job) = windows::spawn(command).map_err(|e| format!("無法啟動連線程序：{e}"))?;
    #[cfg(unix)]
    let mut child = {
        use std::os::unix::process::CommandExt;
        command.process_group(0).spawn().map_err(|e| format!("無法啟動連線程序：{e}"))?
    };
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let failed = AtomicBool::new(false);
    thread::scope(|scope| {
        let out = scope.spawn(|| {
            let result = consume(stdout);
            if result.is_err() { failed.store(true, Ordering::Release); }
            result
        });
        let err = scope.spawn(move || {
            let mut bytes = Vec::new();
            let mut chunk = [0; 8192];
            loop {
                let count = stderr.read(&mut chunk).map_err(|e| e.to_string())?;
                if count == 0 { return Ok::<_, String>(bytes); }
                let keep = count.min((256 * 1024usize).saturating_sub(bytes.len()));
                bytes.extend_from_slice(&chunk[..keep]);
            }
        });
        let writer = scope.spawn(move || stdin.write_all(&input));
        let started = Instant::now();
        let mut consumer_failed = false;
        let result = loop {
            // Observe an SSH exit before the secondary EOF/parser error, so an
            // actual transport timeout is not mislabeled as incomplete JSON.
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(e) => break Err(e.to_string()),
                Ok(None) => {},
            }
            if failed.load(Ordering::Acquire) {
                consumer_failed = true;
                break Err("無法讀取遠端統計".to_string());
            }
            if started.elapsed() >= timeout {
                break Err("遠端作業逾時，已保留完成的統計；請稍後重試".to_string());
            }
            thread::sleep(Duration::from_millis(25));
        };
        // ProxyCommand can outlive ssh and hold all three pipes open, even
        // after a successful exit. Release the tree before joining any I/O.
        #[cfg(windows)]
        {
            // On timeout stop only the SSH parent first, closing the proxy pipes.
            if result.is_err() { let _ = child.kill(); }
            windows::finish(job);
        }
        #[cfg(unix)]
        unsafe {
            // process_group(0) made the child's PID its private group ID.
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
        #[cfg(not(windows))]
        if result.is_err() { let _ = child.kill(); }
        let _ = child.wait();
        let write_result = writer.join();
        let stdout = out.join().map_err(|_| "讀取資料失敗".to_string())?;
        let stderr = err.join().map_err(|_| "讀取錯誤資訊失敗".to_string())??;
        if consumer_failed { return Err(stdout.err().unwrap_or_else(|| "無法讀取遠端統計".into())); }
        let status = result?;
        if !status.success() && stdout.is_err() {
            let text = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(if text.is_empty() { "遠端作業中斷，已保留完成的統計；請稍後重試".into() } else { text });
        }
        if status.success() { write_result.map_err(|_| "傳送資料失敗")?.map_err(|e| e.to_string())?; }
        Ok(StreamOutput { status, stdout: stdout?, stderr })
    })
}

pub fn bounded_output(command: &mut Command, input: Vec<u8>, timeout: Duration) -> Result<Output, String> {
    let output = bounded_stream(command, input, timeout, |stdout| {
        let max = 256 * 1024 * 1024;
        let mut bytes = Vec::new();
        stdout.take(max + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > max { return Err("遠端回應超過安全大小限制".into()); }
        Ok(bytes)
    })?;
    Ok(Output { status: output.status, stdout: output.stdout, stderr: output.stderr })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Allow a cold Python launch on shared Windows runners, but fail well
    // before a leaked proxy could close the inherited pipes on its own.
    const PROXY_TIMEOUT: Duration = Duration::from_secs(8);
    const CLEANUP_LIMIT: Duration = Duration::from_secs(15);

    #[cfg(windows)]
    #[test]
    fn proxy_can_finish_after_parent_exit() {
        let mut command = Command::new("python");
        command.args(["-I", "-S", "-c"]).arg(r#"
import subprocess, sys
subprocess.Popen([sys.executable, "-I", "-S", "-c",
    "import sys;sys.stdin.read();print('closed',flush=True)"],
    stdin=subprocess.PIPE, stdout=sys.stdout, stderr=sys.stderr)
"#);
        let output = bounded_output(&mut command, vec![], PROXY_TIMEOUT).unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "closed");
    }

    fn proxy_command(parent_sleep: u32) -> Command {
        let mut command = Command::new(if cfg!(windows) { "python" } else { "python3" });
        command.args(["-I", "-S", "-c"]).arg(r#"
import subprocess, sys, time
subprocess.Popen([sys.executable, "-I", "-S", "-c", "import time; time.sleep(30)"],
                 stdin=sys.stdin, stdout=sys.stdout, stderr=sys.stderr)
print("proxy started", flush=True)
time.sleep(int(sys.argv[1]))
"#).arg(parent_sleep.to_string());
        command
    }

    #[test]
    fn exited_parent_cannot_leave_proxy_holding_pipes() {
        let start = Instant::now();
        let output = bounded_output(&mut proxy_command(0), vec![], PROXY_TIMEOUT).unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "proxy started");
        assert!(start.elapsed() < CLEANUP_LIMIT);
    }

    #[test]
    fn timeout_releases_inherited_pipes_even_with_blocked_stdin() {
        let start = Instant::now();
        let mut started = false;
        let result = bounded_stream(&mut proxy_command(30), vec![0; 1024 * 1024], PROXY_TIMEOUT, |stdout| {
            use std::io::{BufRead, BufReader};
            let mut line = String::new();
            BufReader::new(stdout).read_line(&mut line).map_err(|e| e.to_string())?;
            started = line.trim() == "proxy started";
            Ok(())
        });
        assert!(started, "proxy did not signal readiness before timeout: {:?}", result.as_ref().err());
        assert!(result.err().unwrap().contains("逾時"));
        assert!(start.elapsed() < CLEANUP_LIMIT);
    }

    #[test]
    fn hung_process_is_killed_and_wait_releases() {
        #[cfg(windows)] let mut command = { let mut c = Command::new("powershell.exe"); c.args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 30"]); c };
        #[cfg(not(windows))] let mut command = { let mut c = Command::new("sleep"); c.arg("30"); c };
        let start = Instant::now();
        assert!(bounded_output(&mut command, vec![], Duration::from_millis(150)).unwrap_err().contains("逾時"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn consumer_error_stops_the_child_without_waiting_for_timeout() {
        #[cfg(windows)] let mut command = { let mut c = Command::new("powershell.exe"); c.args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 30"]); c };
        #[cfg(not(windows))] let mut command = { let mut c = Command::new("sleep"); c.arg("30"); c };
        let start = Instant::now();
        let result = bounded_stream(&mut command, vec![], Duration::from_secs(20), |_| Err::<(), _>("record limit".into()));
        assert_eq!(result.err().as_deref(), Some("record limit"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
