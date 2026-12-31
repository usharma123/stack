//! What stands between the clients and an engine that ends when nobody asks it. It passes on every byte and reads none,
//! so it knows of each request, however the engine answers it.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How many connections are open and when that last changed. Nothing once it is shut.
#[derive(Clone)]
pub struct Front(Arc<Mutex<Option<(usize, Instant)>>>);

impl Front {
    /// Pass on what comes to `listener`, also while the engine does not listen yet: who asks too early is turned away, but
    /// has asked. Each connection takes two files, more than some systems allow a program at first.
    pub fn open(listener: TcpListener, engine: SocketAddr) -> Self {
        let mut files = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut files) };
        files.rlim_cur = files.rlim_cur.max(files.rlim_max.min(4096));
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &files) };
        let front = Self(Arc::new(Mutex::new(Some((0, Instant::now())))));
        let door = front.clone();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                if !door.count(|open| open + 1) {
                    return;
                }
                let open = Open(door.clone());
                _ = thread::Builder::new().spawn(move || {
                    let _open = open;
                    _ = pass(client, engine);
                });
            }
        });
        front
    }

    /// Whether it is still open. The time without a request begins anew.
    fn count(&self, change: impl Fn(usize) -> usize) -> bool {
        let mut now = self.0.lock().unwrap();
        *now = now.map(|(open, _)| (change(open), Instant::now()));
        now.is_some()
    }

    /// Shut it for good if no connection is open and it was so for a time that is `over`. A request is passed on and
    /// answered to its end, or it is turned away.
    pub fn shut(&self, over: impl FnOnce(Duration) -> bool) -> bool {
        self.0.lock().unwrap().take_if(|(open, last)| *open == 0 && over(last.elapsed())).is_some()
    }
}

/// A connection that is counted until this is dropped, which it also is if no thread can be made for it.
struct Open(Front);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.count(|open| open - 1);
    }
}

/// Bring what `client` says to the engine and back, until the engine has said all. A client that has said all still listens,
/// but one whose connection broke does not, also while the engine takes nothing. What the engine refuses is thrown away.
fn pass(client: TcpStream, engine: SocketAddr) -> io::Result<()> {
    let engine = TcpStream::connect(engine)?;
    _ = client.set_nodelay(true).and(engine.set_nodelay(true));
    engine.set_write_timeout(Some(Duration::from_secs(1)))?;
    thread::scope(|both| {
        thread::Builder::new().spawn_scoped(both, || {
            let mut said = [0; 1 << 14];
            loop {
                match (&client).read(&mut said) {
                    Ok(0) => break engine.shutdown(Shutdown::Write),
                    Ok(size) if tell(&engine, &said[..size], &client) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    _ => break engine.shutdown(Shutdown::Both),
                }
            }
        })?;
        _ = io::copy(&mut &engine, &mut &client);
        engine.shutdown(Shutdown::Both).and(client.shutdown(Shutdown::Both))
    })
}

/// Give the engine all that was `said`, however long it takes. False if the connection of the client broke meanwhile, which
/// the system tells only once.
fn tell(mut engine: &TcpStream, mut said: &[u8], client: &TcpStream) -> bool {
    use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    while !said.is_empty() {
        match engine.write(said) {
            Ok(size) => said = &said[size..],
            Err(e) if e.kind() == Interrupted => {}
            Err(e) if [TimedOut, WouldBlock].contains(&e.kind()) => match client.take_error() {
                Ok(None) => {}
                _ => return false,
            },
            Err(_) => return true,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    /// An engine that hands each connection to `answer`, and the address of the front before it.
    fn engine(answer: impl Fn(TcpStream) + Send + Sync + 'static) -> (Front, SocketAddr) {
        let [engine, clients] = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
        let (behind, reached) = (engine.local_addr().unwrap(), clients.local_addr().unwrap());
        let answer = Arc::new(answer);
        thread::spawn(move || {
            for client in engine.incoming().flatten() {
                let answer = answer.clone();
                thread::spawn(move || answer(client));
            }
        });
        (Front::open(clients, behind), reached)
    }

    /// All that comes back for `question`, whose end the engine is told, or nothing if it was turned away.
    fn ask(address: SocketAddr, question: &[u8]) -> Vec<u8> {
        let mut answer = Vec::new();
        _ = TcpStream::connect(address).and_then(|mut engine| {
            engine.write_all(question)?;
            engine.shutdown(Shutdown::Write)?;
            engine.read_to_end(&mut answer)
        });
        answer
    }

    /// Once it is shut the engine has no request, and gets none from the client, who goes on asking.
    #[test]
    fn a_request_without_a_pause_before_it_is_answered_whole_or_turned_away() {
        for _ in 0..20 {
            let shut = Arc::new(AtomicBool::new(false));
            let [answered, open] = [(); 2].map(|()| Arc::new(AtomicUsize::new(0)));
            let (ended, whole, asked) = (shut.clone(), answered.clone(), open.clone());
            let (front, address) = engine(move |mut client| {
                if !matches!(client.read(&mut [0]), Ok(1)) {
                    return;
                }
                asked.fetch_add(1, SeqCst);
                for part in [b"half", b"done"] {
                    if ended.load(SeqCst) {
                        return;
                    }
                    client.write_all(part).unwrap();
                    thread::sleep(Duration::from_millis(1));
                }
                asked.fetch_sub(1, SeqCst);
            });
            let client = thread::spawn(move || loop {
                match &ask(address, b"?")[..] {
                    b"" => return,
                    answer => assert_eq!(answer, b"halfdone"),
                }
                whole.fetch_add(1, SeqCst);
            });
            while answered.load(SeqCst) < 2 || !front.shut(|_| true) {
                thread::yield_now();
            }
            shut.store(true, SeqCst);
            client.join().expect("no answer is cut");
            assert_eq!(open.load(SeqCst), 0, "the engine had a request when it was shut, or got one later");
        }
    }

    #[test]
    fn a_client_whose_connection_breaks_does_not_keep_the_front_open_while_the_engine_says_nothing() {
        let (heard, hears) = std::sync::mpsc::channel();
        let (front, address) = engine(move |mut client| {
            client.read_exact(&mut [0]).unwrap();
            heard.send(()).unwrap();
            _ = client.read_to_end(&mut Vec::new());
            thread::sleep(Duration::from_secs(60));
        });
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"?").unwrap();
        hears.recv().unwrap();
        assert!(!front.shut(|_| true));
        reset(client);
        shuts(&front);
    }

    #[test]
    fn a_client_whose_connection_breaks_while_the_engine_takes_nothing_does_not_keep_the_front_open() {
        let (front, address) = engine(|client| {
            thread::sleep(Duration::from_secs(60));
            drop(client);
        });
        let mut client = TcpStream::connect(address).unwrap();
        client.set_write_timeout(Some(Duration::from_millis(100))).unwrap();
        while client.write(&[0; 1 << 16]).is_ok() {}
        reset(client);
        shuts(&front);
    }

    /// Break the connection as a program that is killed with unread bytes does.
    fn reset(client: TcpStream) {
        let resets = libc::linger { l_onoff: 1, l_linger: 0 };
        let size = size_of::<libc::linger>() as libc::socklen_t;
        let set = unsafe {
            let resets = (&raw const resets).cast();
            libc::setsockopt(client.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, resets, size)
        };
        assert_eq!(set, 0);
    }

    /// Wait until no connection is open.
    fn shuts(front: &Front) {
        let until = Instant::now() + Duration::from_secs(5);
        while !front.shut(|_| true) {
            assert!(Instant::now() < until, "it waits for an answer that nobody can get");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn what_is_said_arrives_unchanged_and_an_open_connection_keeps_the_front_open() {
        let (front, address) = engine(|mut client| {
            let mut question = vec![1];
            client.read_exact(&mut question).unwrap();
            if question == [0] {
                thread::sleep(Duration::from_millis(1300));
            }
            client.read_to_end(&mut question).unwrap();
            question.reverse();
            client.write_all(&question).unwrap();
        });
        let question: Vec<u8> = (0..8 << 20).map(|n: u32| (n % 251) as u8).collect();
        let answer = ask(address, &question);
        assert!(answer.iter().rev().eq(&question), "{} bytes came back", answer.len());
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"ab").unwrap();
        let open = || front.0.lock().unwrap().unwrap().0;
        while open() == 0 {
            thread::yield_now();
        }
        assert!(!front.shut(|_| true));
        assert_eq!(ask(address, b"ab"), b"ba", "a second one meanwhile");
        while open() == 2 {
            thread::yield_now();
        }
        assert!(!front.shut(|_| true), "the first one is still open");
        client.shutdown(Shutdown::Write).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert_eq!(answer, "ba");
        while !front.shut(|_| true) {
            thread::yield_now();
        }
        assert_eq!(ask(address, b"ab"), b"");
    }
}
