use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::{FromRawFd, IntoRawFd};
use std::thread;

fn should_drop_stderr_line(line: &str) -> bool {
    // Drop typical libasound spam.
    // Some backends may prefix with brackets or other chars.
    if line.contains("ALSA lib") {
        return true;
    }

    // Suppress only this known noisy probe line when source is empty.
    // Example:
    // [2026-..Z ERROR symphonia_core::probe] probe reach EOF at 0 bytes.
    line.contains("probe reach EOF at 0 bytes")
}

/// Installs a stderr filter that drops libasound (ALSA) spam lines like:
/// `ALSA lib pcm.c:... underrun occurred`
///
/// This prevents stderr output from corrupting the TUI screen while keeping
/// other stderr logs (including env_logger) working.
pub fn install_alsa_stderr_filter() {
    // Only install once.
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        // Duplicate the original stderr fd so we can forward non-ALSA lines.
        let orig_fd = libc::dup(libc::STDERR_FILENO);
        if orig_fd < 0 {
            return;
        }

        // Create a pipe and redirect stderr to its write end.
        let mut fds = [0i32; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            let _ = libc::close(orig_fd);
            return;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];

        if libc::dup2(write_fd, libc::STDERR_FILENO) < 0 {
            let _ = libc::close(orig_fd);
            let _ = libc::close(read_fd);
            let _ = libc::close(write_fd);
            return;
        }

        // Close the extra write end; stderr now points to the pipe.
        let _ = libc::close(write_fd);
        let _ = libc::close(orig_fd);

        // Move read_fd into Rust File.
        let reader_file = File::from_raw_fd(read_fd);

        const MAX_STDERR_LOG_BYTES: u64 = 1024 * 1024;
        let log_file = directories::BaseDirs::new().and_then(|d| {
            let log_dir = d.cache_dir().join("tune");
            let _ = std::fs::create_dir_all(&log_dir);
            let log_path = log_dir.join("tune_stderr.log");
            let truncate = std::fs::metadata(&log_path)
                .map(|m| m.len() > MAX_STDERR_LOG_BYTES)
                .unwrap_or(false);
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true);
            if truncate {
                opts.truncate(true);
            } else {
                opts.append(true);
            }
            opts.open(log_path).ok()
        });

        thread::spawn(move || {
            let mut log_file = log_file;
            let mut reader = BufReader::new(reader_file);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break, // EOF
                    Ok(_) => {
                        if should_drop_stderr_line(&line) {
                            continue;
                        }
                        if let Some(f) = log_file.as_mut() {
                            let _ = f.write_all(line.as_bytes());
                            let _ = f.flush();
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        // Prevent accidental close of the now-redirected stderr by any File drop.
        let _ = File::from_raw_fd(libc::STDERR_FILENO).into_raw_fd();
    });
}
