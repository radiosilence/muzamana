//! A checklist on a real terminal. This is a test binary of its own because
//! it opens a pty and then marks the main side close-on-exec, and in that
//! window any process another test thread spawns inherits the main side and
//! holds the terminal open, so the hangup this test waits for never comes.

#![cfg(unix)]

use std::fs;
use std::process::Command;

/// A checklist whose terminal hangs up (a closed window, a dropped ssh
/// session) ends the copy instead of waiting on a terminal that is gone.
#[test]
fn a_checklist_ends_when_its_terminal_hangs_up() {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("big.bin"), vec![1; 3_000_000]).unwrap();
    fs::write(src.join("sub/mid.bin"), vec![2; 300_000]).unwrap();
    fs::write(src.join("notes.txt"), "hello\n").unwrap();
    let (mut main, side) = {
        let (mut m, mut s) = (0, 0);
        // SAFETY: two out-parameters for the descriptors, the rest left to
        // the defaults.
        let r = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
        // mza must not inherit the main side, or it holds its own
        // terminal open and no hangup comes.
        // SAFETY: m is the descriptor openpty just returned.
        assert_eq!(unsafe { libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
        // SAFETY: openpty returned both as new descriptors owned here.
        unsafe { (fs::File::from_raw_fd(m), OwnedFd::from_raw_fd(s)) }
    };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mza"));
    cmd.env("XDG_CACHE_HOME", t.path().join("cache"))
        .env_remove("MZA_PROXY");
    // SAFETY: setsid and ioctl are async-signal-safe. mza gets the
    // terminal as its controlling terminal, as a shell in a window does.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .args(["--pick", "*.bin"])
        .arg(format!("{}/", src.display()))
        .arg(t.path().join("dst"))
        .stdin(side.try_clone().unwrap())
        .stdout(side.try_clone().unwrap())
        .stderr(side)
        .spawn()
        .unwrap();

    let mut shown = Vec::new();
    let mut buf = [0; 4096];
    while !String::from_utf8_lossy(&shown).contains("Pick files") {
        let n = main.read(&mut buf).unwrap();
        assert!(n > 0, "the terminal closed before the checklist showed");
        shown.extend_from_slice(&buf[..n]);
    }
    // Hang up while the checklist waits for a key, not while it starts.
    std::thread::sleep(Duration::from_millis(500));
    drop(main);

    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            panic!("mza kept running after its terminal hung up");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!t.path().join("dst/big.bin").exists());
}
