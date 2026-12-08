//! Hardware self-tests: exercise the bridge and the link layer on real switches
//! (see docs/hardware.md). Ports of `loopback` and `link` from `selftest.py`.

use crate::link::{now_mono, LinkSession, Transport};
use crate::protocol as pr;
use crate::usb::{find_ends, BridgeEnd, UsbTransport};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// All bridge ends on this computer, ordered by (bus, port).
fn open_all() -> Vec<BridgeEnd> {
    let mut devs = find_ends();
    devs.sort_by_key(|d| (d.bus_number(), crate::usb::port_path(d)));
    devs.into_iter().filter_map(|d| BridgeEnd::open(d).ok()).collect()
}

/// Deterministic bulk payload so two computers can verify each other's data without sharing a file.
pub fn pattern(tag: &[u8], n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n + 32);
    let mut block = tag.to_vec();
    while out.len() < n {
        block = Sha256::digest(&block).to_vec();
        out.extend_from_slice(&block);
    }
    out.truncate(n);
    out
}

fn digest(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// Send packets from one end to the other (both ends on this machine) and verify they arrive intact.
pub fn cmd_loopback(count: u32) -> i32 {
    let mut ends = open_all();
    if ends.len() < 2 {
        println!("need two bridge ends (connect both switch upstream ports to this machine)");
        return 1;
    }
    let mut dst = ends.remove(1);
    let mut src = ends.remove(0);
    let (sp, dp) = (src.port().to_string(), dst.port().to_string());
    let mut ok = 0;
    let t = Duration::from_millis(4000);
    for i in 0..count {
        let pkt = match pr::packet(pr::T_DATA, &i.to_le_bytes(), 1, 0, 0) {
            Ok(p) => p,
            Err(e) => {
                println!("packet {i}: cannot build ({e})");
                return 2;
            }
        };
        let len = pkt.len();
        let (tx, rx) = mpsc::channel();
        // the receiver must be pending before the sender starts
        let receiver = std::thread::spawn(move || {
            let r = dst.recv(len, t, t);
            let _ = tx.send(r);
            dst
        });
        std::thread::sleep(Duration::from_millis(100));
        let sent = src.send(&pkt, t, t);
        let got = rx.recv_timeout(Duration::from_secs(8));
        dst = receiver.join().expect("receiver thread");
        match (&sent, &got) {
            (Ok(()), Ok(Ok(p))) if p[..len.min(p.len())] == pkt[..] => ok += 1,
            _ => {
                println!("packet {i}: FAILED {:?} / {:?}", sent.err().map(|e| e.to_string()), got.ok().and_then(|r| r.err()).map(|e| e.to_string()));
                src.reset();
                dst.reset();
            }
        }
    }
    println!("{ok}/{count} packets delivered intact ({sp} -> {dp})");
    if ok == count {
        0
    } else {
        2
    }
}

/// A link session driven on its own thread, as the daemon does.
struct Runner {
    session: Arc<Mutex<LinkSession<Box<dyn Transport + Send>>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

type Seen = Arc<Mutex<Vec<(u32, String, usize)>>>;

impl Runner {
    fn new(end: BridgeEnd, master: bool, seen: Seen, errors: Arc<Mutex<Vec<String>>>, notify: mpsc::Sender<()>) -> Self {
        let transport: Box<dyn Transport + Send> = Box::new(UsbTransport::new(end));
        let on_message: Box<dyn FnMut(u32, u32, &[u8]) + Send> = Box::new(move |channel, _id, data| {
            seen.lock().unwrap().push((channel, digest(data), data.len()));
            let _ = notify.send(());
        });
        let on_error = Box::new(move |e: &crate::errors::TransportError| errors.lock().unwrap().push(e.to_string()));
        let session = LinkSession::new(transport, master, on_message, on_error, 0.02, 8.0, 1.0, 0.15);
        Self { session: Arc::new(Mutex::new(session)), stop: Arc::new(AtomicBool::new(false)), thread: None }
    }

    fn start(&mut self) {
        let (s, stop) = (self.session.clone(), self.stop.clone());
        self.thread = Some(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                s.lock().unwrap().step();
                std::thread::yield_now();
            }
        }));
    }

    fn send(&self, channel: u32, data: &[u8]) {
        self.session.lock().unwrap().send_message(channel, data);
    }

    /// Wait until every queued chunk has been sent: finishing our receive first must not abandon our own last chunk.
    fn flush(&self, timeout: f64) {
        let deadline = now_mono() + timeout;
        while now_mono() < deadline && self.session.lock().unwrap().queued_chunks() > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn stop(&mut self) -> String {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let s = self.session.lock().unwrap();
        let mut stats: Vec<_> = s.stats.iter().collect();
        stats.sort();
        format!("{stats:?}")
    }
}

fn wait_for(rx: &mpsc::Receiver<()>, seen: &Seen, want: usize, timeout: f64) -> bool {
    let deadline = now_mono() + timeout;
    while seen.lock().unwrap().len() < want {
        let left = deadline - now_mono();
        if left <= 0.0 || rx.recv_timeout(Duration::from_secs_f64(left.min(0.5))).is_err() && now_mono() >= deadline {
            return seen.lock().unwrap().len() >= want;
        }
    }
    true
}

fn expected(small: &[u8], big: &[u8]) -> Vec<(u32, String, usize)> {
    let mut v = vec![(1, digest(small), small.len()), (2, digest(big), big.len())];
    v.sort();
    v
}

fn sorted(seen: &Seen) -> Vec<(u32, String, usize)> {
    let mut v = seen.lock().unwrap().clone();
    v.sort();
    v
}

/// One side of the two-computer link test: `link --role master` on one computer and `--role slave` on the other.
fn link_peer(role: &str, mib: usize, timeout: f64) -> i32 {
    let mut ends = open_all();
    if ends.is_empty() {
        println!("no bridge end found (see `openaten list`)");
        return 1;
    }
    let master = role == "master";
    let peer = if master { "slave" } else { "master" };
    let (seen, errors) = (Seen::default(), Arc::new(Mutex::new(Vec::new())));
    let (tx, rx) = mpsc::channel();
    let mut r = Runner::new(ends.remove(0), master, seen.clone(), errors.clone(), tx);
    let small = format!("hello from {role}").into_bytes();
    let big = pattern(role.as_bytes(), mib << 20);
    r.start();
    let t0 = now_mono();
    r.send(1, &small);
    r.send(2, &big);
    let ok = wait_for(&rx, &seen, 2, timeout);
    r.flush(timeout);
    let dt = now_mono() - t0;
    let stats = r.stop();
    let want = expected(format!("hello from {peer}").as_bytes(), &pattern(peer.as_bytes(), mib << 20));
    let intact = sorted(&seen) == want;
    let errs = errors.lock().unwrap().clone();
    println!("{role}: delivered={ok} intact={intact} errors={errs:?} in {dt:.2}s");
    println!("{stats}");
    if ok && intact && errs.is_empty() {
        0
    } else {
        2
    }
}

/// Run both link roles over the two ends on this host (or one role with `--role`): messages both ways plus a large transfer.
pub fn cmd_link(role: Option<&str>, mib: usize, timeout: f64) -> i32 {
    if let Some(r) = role {
        return link_peer(r, mib, timeout);
    }
    let mut ends = open_all();
    if ends.len() < 2 {
        println!("need two bridge ends");
        return 1;
    }
    let slave_end = ends.remove(1);
    let master_end = ends.remove(0);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let (ms, ss) = (Seen::default(), Seen::default());
    let (mtx, mrx) = mpsc::channel();
    let (stx, srx) = mpsc::channel();
    let mut master = Runner::new(master_end, true, ms.clone(), errors.clone(), mtx);
    let mut slave = Runner::new(slave_end, false, ss.clone(), errors.clone(), stx);
    slave.start();
    master.start();
    let mut big = vec![0u8; mib << 20];
    let _ = getrandom::getrandom(&mut big);
    let (small_m, small_s) = (b"hello from master".to_vec(), b"hello from slave".to_vec());
    let t0 = now_mono();
    master.send(1, &small_m);
    slave.send(1, &small_s);
    master.send(2, &big);
    slave.send(2, &big);
    let ok = wait_for(&mrx, &ms, 2, 60.0) & wait_for(&srx, &ss, 2, 60.0);
    let dt = now_mono() - t0;
    let (sm, ssn) = (master.stop(), slave.stop());
    let intact = sorted(&ms) == expected(&small_s, &big) && sorted(&ss) == expected(&small_m, &big);
    let moved = 2.0 * big.len() as f64 / 1e6;
    let errs = errors.lock().unwrap().clone();
    println!("delivered={ok} intact={intact} errors={errs:?} in {dt:.2}s ({:.1} MB/s both directions combined)", moved / dt);
    println!("master {sm}");
    println!("slave  {ssn}");
    if ok && intact && errs.is_empty() {
        0
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_is_deterministic_and_tag_dependent() {
        assert_eq!(pattern(b"master", 100), pattern(b"master", 100));
        assert_ne!(pattern(b"master", 100), pattern(b"slave", 100));
        assert_eq!(pattern(b"x", 5000).len(), 5000);
        assert_eq!(&pattern(b"x", 10)[..], &pattern(b"x", 5000)[..10]);
    }

    #[test]
    fn expected_is_order_independent() {
        let a = expected(b"s", b"big");
        let mut b = vec![(2, digest(b"big"), 3), (1, digest(b"s"), 1)];
        b.sort();
        assert_eq!(a, b);
    }
}
