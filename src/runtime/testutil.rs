//! Loopback HTTP fixtures for the runtime's tests (and `setup`'s): no test reaches the network.

/// Run the calling test again in a process of its own, where no other test's fork holds a copy of
/// its open lock files. False in that process, which is to go on with the test.
pub(crate) fn rerun_alone() -> bool {
    const ALONE: &str = "STACK_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return false;
    }
    let thread = std::thread::current();
    let name = thread.name().expect("libtest names its test threads");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args([name, "--exact", "--test-threads=1"]).env(ALONE, "1");
    let run = crate::process::capture(&mut command, std::time::Duration::from_secs(60), 1 << 20).unwrap();
    assert!(!run.timed_out && run.exit_code == Some(0) && run.stdout.contains("test result: ok. 1 passed;"),
        "{name} failed in a process of its own\nstdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    true
}

pub(crate) struct OneShotFixture {
    pub(crate) addr: std::net::SocketAddr,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OneShotFixture {
    pub(crate) fn spawn(response: Vec<u8>) -> Self {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            if stop_flag.load(Ordering::SeqCst) {
                return;
            }
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
            if let Ok(clone) = stream.try_clone() {
                let mut reader = BufReader::new(clone);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
            }
            let _ = stream.write_all(&response);
        });
        Self { addr, stop, handle: Some(handle) }
    }
}

impl Drop for OneShotFixture {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect_timeout(&self.addr, std::time::Duration::from_secs(1));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Serves every connection it accepts with `respond(n)` (`n` counting from 0) until dropped.
pub(crate) struct RedirectFixture {
    pub(crate) addr: std::net::SocketAddr,
    served: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop_tx: std::sync::mpsc::Sender<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RedirectFixture {
    pub(crate) fn spawn(respond: impl Fn(usize, std::net::TcpStream, &std::sync::mpsc::Receiver<()>) + Send + 'static) -> Self {
        use std::io::{BufRead, BufReader};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::sync::Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { return };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
                if let Ok(clone) = stream.try_clone() {
                    let mut reader = BufReader::new(clone);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                        line.clear();
                    }
                }
                respond(count.fetch_add(1, Ordering::SeqCst), stream, &stop_rx);
            }
        });
        Self { addr, served, stop, stop_tx, handle: Some(handle) }
    }

    pub(crate) fn served(&self) -> usize {
        self.served.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for RedirectFixture {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.stop_tx.send(());
        let _ = std::net::TcpStream::connect_timeout(&self.addr, std::time::Duration::from_secs(1));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) struct ProxyFixture {
    pub(crate) addr: std::net::SocketAddr,
    stop_tx: std::sync::mpsc::Sender<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ProxyFixture {
    pub(crate) fn spawn(
        serve: impl FnOnce(std::net::TcpStream, std::sync::mpsc::Receiver<()>) + Send + 'static,
    ) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            if stop_rx.try_recv().is_ok() {
                return;
            }
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
            serve(stream, stop_rx);
        });
        Self {
            addr,
            stop_tx,
            handle: Some(handle),
        }
    }
}

impl Drop for ProxyFixture {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
        let _ = std::net::TcpStream::connect_timeout(
            &self.addr,
            std::time::Duration::from_secs(1),
        );
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// A reply of 200 with `body`, its exact length announced.
pub(crate) fn ok(body: &[u8]) -> Vec<u8> {
    let mut response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
    response.extend_from_slice(body);
    response
}

/// Serves `response` to every connection, counting them.
pub(crate) fn serve(response: Vec<u8>) -> RedirectFixture {
    RedirectFixture::spawn(move |_, mut stream, _| {
        use std::io::Write;
        let _ = stream.write_all(&response);
    })
}

/// Downloads over plain HTTP, straight to the fixture.
pub(crate) fn plain_http() -> ureq::config::Config {
    crate::runtime::fetch::config(std::time::Duration::from_secs(60)).https_only(false).proxy(None).build()
}

/// The server a test runs against, as `find` finds it. The test's name must start with
/// `real_server_`: CI's Services jobs run the library tests of that name against Stack's own
/// releases, with `STACK_REQUIRE_PGTEMPLATE` set, where a server not found fails the test. Elsewhere
/// it skips the test.
pub(crate) fn real_server<T>(find: impl FnOnce() -> Result<T, String>) -> Option<T> {
    let thread = std::thread::current();
    let test = thread.name().unwrap_or_default();
    assert!(test.contains("::real_server_"), "{test} uses a real server, so its name must start with real_server_");
    let found = find();
    if let Err(why) = &found {
        assert!(std::env::var_os("STACK_REQUIRE_PGTEMPLATE").is_none(), "STACK_REQUIRE_PGTEMPLATE is set: {why}");
        eprintln!("skipping: {why}");
    }
    found.ok()
}

/// Each release of `tool` installed in Stack's store under `data` (an entry
/// `<data>/store/<tool>/<version>/<entry>`) whose `bin` holds every one of `bins`, as its
/// numeric version components and that `bin`, oldest first. Real-server tests use it to find
/// servers `stack install` put there.
pub(crate) fn store_bins(data: &std::path::Path, tool: &str, bins: &[&str]) -> Vec<(Vec<u32>, std::path::PathBuf)> {
    let mut found = Vec::new();
    let Ok(versions) = std::fs::read_dir(data.join("store").join(tool)) else { return found };
    for version in versions.flatten() {
        let name = version.file_name().to_string_lossy().into_owned();
        let Some(parts) = name.split('.').map(|p| p.parse().ok()).collect::<Option<Vec<u32>>>() else { continue };
        let Ok(entries) = std::fs::read_dir(version.path()) else { continue };
        for entry in entries.flatten() {
            let bin = entry.path().join("bin");
            if bins.iter().all(|b| bin.join(b).is_file()) {
                found.push((parts.clone(), bin));
            }
        }
    }
    found.sort();
    found
}
