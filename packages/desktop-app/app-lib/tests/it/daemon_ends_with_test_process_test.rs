//! A daemon a test started ends when the test process that started it is
//! killed, because a kill runs no destructors and `SpawnedDaemon`'s `Drop`
//! never runs.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nodespace_app_test_support::SpawnedDaemon;

const ROLE_ENV: &str = "NODESPACE_TEST_DAEMON_PARENT_ROLE";
const ROLE_TEST: &str = "daemon_ends_with_test_process_test::parent_role";

fn process_is_running(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn wait_until_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_is_running(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !process_is_running(pid)
}

/// Run only as the child of `daemon_ends_when_its_test_process_is_killed`:
/// spawns a daemon, reports its pid and waits to be killed.
#[test]
fn parent_role() {
    if std::env::var_os(ROLE_ENV).is_none() {
        return;
    }
    let daemon = SpawnedDaemon::spawn();
    println!("DAEMON_PID={}", daemon.pid());
    std::thread::sleep(Duration::from_secs(600));
}

#[test]
fn daemon_ends_when_its_test_process_is_killed() {
    let mut parent = Command::new(std::env::current_exe().unwrap())
        .args([ROLE_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the parent test process");

    let stdout = parent.stdout.take().unwrap();
    let daemon_pid: u32 = BufReader::new(stdout)
        .lines()
        .map_while(Result::ok)
        .find_map(|line| {
            line.split_once("DAEMON_PID=")
                .map(|(_, pid)| pid.to_owned())
        })
        .expect("the parent reports its daemon's pid")
        .parse()
        .unwrap();
    assert!(process_is_running(daemon_pid), "the daemon starts running");

    // Let the daemon finish starting: one still starting up can end on its own
    // when its log pipe closes, which would hide a leak.
    std::thread::sleep(Duration::from_secs(3));
    assert!(process_is_running(daemon_pid), "the daemon keeps running");

    parent.kill().expect("kill the parent without destructors");
    let _ = parent.wait();

    let gone = wait_until_gone(daemon_pid, Duration::from_secs(15));
    if !gone {
        // SAFETY: ends the leaked daemon this test started.
        unsafe { libc::kill(daemon_pid as libc::pid_t, libc::SIGKILL) };
    }
    assert!(gone, "the daemon outlived its killed test process");
}

#[test]
fn daemon_and_its_watcher_end_on_a_normal_drop() {
    let daemon = SpawnedDaemon::spawn();
    let pid = daemon.pid();
    drop(daemon);
    assert!(
        wait_until_gone(pid, Duration::from_secs(5)),
        "the daemon ends when its fixture is dropped"
    );
}
