//! What reaches the tracker over the network. A process of its own: starting
//! a tracker is for the whole process.

#![allow(clippy::unwrap_used, reason = "a test's helper")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// Everything sent to `listener`, until nothing comes for a second.
fn serve(listener: &TcpListener) -> String {
    let mut all = String::new();
    listener.set_nonblocking(true).unwrap();
    let mut quiet = 0;
    while quiet < 20 {
        let Ok((mut stream, _)) = listener.accept() else {
            quiet += 1;
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        quiet = 0;
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut bytes = [0; 8_192];
        while let Ok(read) = stream.read(&mut bytes) {
            if read == 0 {
                break;
            }
            all.push_str(&String::from_utf8_lossy(&bytes[..read]));
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}")
            .unwrap();
    }
    all
}

#[test]
fn a_crash_and_a_problem_reach_the_tracker() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || serve(&listener));
    let tracker = faults::start(&format!("http://thekey@127.0.0.1:{port}/7"), "app@1.2.3").unwrap();
    let crashed = std::thread::spawn(|| panic!("the worker fell over")).join();
    assert!(crashed.is_err());
    faults::problem("the scheduler couldn't read its schedules", "store down");
    drop(tracker);
    let got = server.join().unwrap();
    assert!(got.contains("/api/7/envelope/"), "{got}");
    for part in [
        "the worker fell over",
        "stacktrace",
        "store down",
        "app@1.2.3",
    ] {
        assert!(got.contains(part), "no {part:?} in {got}");
    }
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let host = host.trim();
    assert!(
        host.is_empty() || !got.contains(&format!("\"server_name\":\"{host}\"")),
        "the machine's name isn't sent"
    );
}
