//! gdb-remote pieces of StikDebug's universal JIT protocol (IOS-JIT-1). The
//! player raises `brk #0xf00d` with the command in x16: 1 prepares a
//! read-execute region of x1 bytes (x0 = null asks the debugger to allocate)
//! and returns it in x0; 0 detaches.

use idevice::{ReadWrite, debug_proxy::DebugProxyClient};
use tokio::time::{Duration, Instant, timeout_at};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type Debugger = DebugProxyClient<Box<dyn ReadWrite>>;

const WINDOW: usize = 16;

struct Session<'a> {
    debugger: &'a mut Debugger,
    deadline: Instant,
    pending: usize,
    sending: bool,
}

pub async fn attach(
    debugger: &mut Debugger,
    pid: u32,
    script: bool,
    progress: &impl Fn(&str),
    deadline: Instant,
) -> Result<()> {
    let mut session = Session {
        debugger,
        deadline,
        pending: 0,
        sending: false,
    };
    timeout_at(deadline, async {
        session.debugger.send_ack().await?;
        session.debugger.send_ack().await?;
        session.expect_ok("QSetDetachOnError:1").await?;
        session.expect_ok("QStartNoAckMode").await?;
        session.debugger.set_ack_mode(false);
        Result::Ok(())
    })
    .await??;
    progress("attaching");
    // Never interrupt a partially received packet at the work deadline.
    // The hard drain limit bounds a silent peer, leaving time to send D.
    let drain = deadline + Duration::from_secs(5);
    let result = timeout_at(drain, async {
        let stop = session.command(&format!("vAttach;{pid:x}")).await?;
        stopped_thread(&stop)?;
        if script {
            progress("preparing");
            session.serve().await?;
        }
        session.check_time()
    })
    .await;
    let detach = timeout_at(drain + Duration::from_secs(3), session.detach()).await;
    result??;
    detach?
}

/// `brk #0xf00d`.
pub const BRK_F00D: u32 = 0xD43E_01A0;
/// TXM accepts a page as debugger-prepared once the debugger wrote to it.
pub const PAGE: u64 = 16 << 10;
pub const X0: u32 = 0;
pub const X1: u32 = 1;
pub const X16: u32 = 0x10;
pub const PC: u32 = 0x20;

/// A complete packet: `$body#checksum`.
pub fn packet(body: &str) -> String {
    let sum = body.bytes().fold(0u8, |sum, byte| sum.wrapping_add(byte));
    format!("${body}#{sum:02x}")
}

/// The packets that write one byte into each page of a region, in order.
pub fn page_writes(address: u64, len: u64) -> impl Iterator<Item = String> {
    (0..len.div_ceil(PAGE)).map(move |page| packet(&format!("M{:x},1:00", address + page * PAGE)))
}

/// The thread a stop reply (`T05thread:1c03;…`) names, or why it names none.
pub fn stopped_thread(reply: &str) -> std::result::Result<&str, String> {
    if reply.starts_with('W') || reply.starts_with('X') {
        return Err(format!("the player exited ({reply})"));
    }
    reply
        .get(3..)
        .filter(|_| reply.starts_with('T'))
        .and_then(|fields| {
            fields
                .split(';')
                .find_map(|field| field.strip_prefix("thread:"))
        })
        .ok_or_else(|| format!("unexpected stop reply {reply:?}"))
}

/// Resumes `tid` with the signal its stop reply (`T<signal>…`) reported.
pub fn forward(stop: &str, tid: &str) -> String {
    format!("vCont;C{}:{tid}", &stop[1..3])
}

/// Little-endian hex bytes, as register and memory reads return them.
pub fn le_value(hex: &str) -> Option<u64> {
    if hex.is_empty() || hex.len() > 16 || !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut value = 0u64;
    for (index, pair) in hex.as_bytes().chunks(2).enumerate() {
        let byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        value |= u64::from(byte) << (8 * index);
    }
    Some(value)
}

/// The register-write packet body for a 64-bit register.
pub fn write_register(tid: &str, number: u32, value: u64) -> String {
    let bytes: String = value
        .to_le_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("P{number:x}={bytes};thread:{tid};")
}

impl Session<'_> {
    fn check_time(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err("JIT helper timed out".into());
        }
        Ok(())
    }

    async fn send(&mut self, packets: &str, count: usize) -> Result<()> {
        self.check_time()?;
        // A cancelled write may have sent any prefix of the window. Mark
        // the stream unsynchronized until the entire send has completed.
        self.pending = count;
        self.sending = true;
        self.debugger.send_raw(packets.as_bytes()).await?;
        self.sending = false;
        Ok(())
    }

    async fn detach(&mut self) -> Result<()> {
        self.debugger.send_raw(packet("D").as_bytes()).await?;
        if self.sending || self.pending != 0 {
            return Err("debugger replies outstanding at detach".into());
        }
        if self.debugger.read_response().await?.as_deref() != Some("OK") {
            return Err("debugger detach failed".into());
        }
        Ok(())
    }

    async fn reply(&mut self) -> Result<String> {
        let response = self
            .debugger
            .read_response()
            .await?
            .ok_or("missing debugger response")?;
        self.pending -= 1;
        Ok(response)
    }

    async fn command(&mut self, body: &str) -> Result<String> {
        self.send(&packet(body), 1).await?;
        self.reply().await
    }

    async fn expect_ok(&mut self, body: &str) -> Result<()> {
        let reply = self.command(body).await?;
        if reply != "OK" {
            return Err(format!("{body}: {reply}").into());
        }
        Ok(())
    }

    async fn prepare(&mut self, address: u64, size: u64) -> Result<()> {
        let mut pages = page_writes(address, size).peekable();
        while pages.peek().is_some() {
            let mut packets = String::new();
            let mut count = 0;
            for page in pages.by_ref().take(WINDOW) {
                packets.push_str(&page);
                count += 1;
            }
            self.send(&packets, count).await?;
            let mut failed = None;
            while self.pending != 0 {
                let response = self.reply().await?;
                if response != "OK" && failed.is_none() {
                    failed = Some(response);
                }
            }
            if let Some(reply) = failed {
                return Err(format!("debugger could not prepare a code page: {reply}").into());
            }
        }
        Ok(())
    }

    async fn register(&mut self, tid: &str, number: u32) -> Result<u64> {
        let reply = self.command(&format!("p{number:x};thread:{tid};")).await?;
        le_value(&reply).ok_or_else(|| "invalid debugger register value".into())
    }

    async fn serve(&mut self) -> Result<()> {
        let info = self.command("qHostInfo").await?;
        let bits: u32 = info
            .split(';')
            .find_map(|f| f.strip_prefix("addressing_bits:"))
            .unwrap_or("47")
            .parse()?;
        let mask = u64::MAX
            .checked_shr(64 - bits)
            .ok_or("invalid address width")?;
        let mut resume = "c".to_owned();
        let mut prepared_any = false;
        let mut last_alloc_error: Option<String> = None;
        loop {
            let stop = self.command(&resume).await?;
            let tid = stopped_thread(&stop)?;
            let pc = self.register(tid, PC).await?;
            let word = self.command(&format!("m{:x},4", pc & mask)).await?;
            if le_value(&word) != Some(u64::from(BRK_F00D)) {
                // Not a JIT request: the player gets its signal, as without a debugger.
                resume = forward(&stop, tid);
                continue;
            }
            resume = "c".to_owned();
            let operation = self.register(tid, X16).await?;
            if operation > 1 {
                return Err(format!("unknown JIT request {operation}").into());
            }
            self.expect_ok(&write_register(tid, PC, pc + 4)).await?;
            if operation == 0 {
                if !prepared_any && let Some(err) = last_alloc_error {
                    return Err(err.into());
                }
                return Ok(());
            }
            let mut address = self.register(tid, X0).await?;
            let size = self.register(tid, X1).await?;
            if address == 0 {
                let reply = self.command(&format!("_M{size:x},rx")).await?;
                if reply.starts_with('E') {
                    // Return 0 in x0 and stay attached so adaptive sizing can
                    // step down to a smaller tier before detaching.
                    last_alloc_error = Some(format!("JIT allocation failed: {reply}"));
                    self.expect_ok(&write_register(tid, X0, 0)).await?;
                    continue;
                }
                address = u64::from_str_radix(&reply, 16)?;
            }
            self.prepare(address, size).await?;
            self.expect_ok(&write_register(tid, X0, address)).await?;
            prepared_any = true;
            last_alloc_error = None;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    // spec: IOS-JIT-1
    #[test]
    fn packets_carry_their_checksum() {
        assert_eq!(packet("c"), "$c#63");
        assert_eq!(packet("QStartNoAckMode"), "$QStartNoAckMode#b0");
    }

    // spec: IOS-JIT-1
    #[test]
    fn every_started_page_is_written() {
        let writes: Vec<_> = page_writes(0x1_0000_0000, PAGE + 1).collect();
        assert_eq!(writes.len(), 2);
        assert!(writes[0].starts_with("$M100000000,1:00#"));
        assert!(writes[1].starts_with("$M100004000,1:00#"));
    }

    // spec: IOS-JIT-1
    #[test]
    fn stop_replies_name_their_thread() {
        assert_eq!(stopped_thread("T05thread:1c03;name:main;"), Ok("1c03"));
        assert!(stopped_thread("W00").is_err());
        assert!(stopped_thread("OK").is_err());
    }

    // spec: IOS-JIT-1
    #[test]
    fn values_are_little_endian() {
        assert_eq!(le_value("a0013ed4"), Some(BRK_F00D as u64));
        assert_eq!(le_value("0040000001000000"), Some(0x1_0000_4000));
        assert_eq!(le_value("xyz"), None);
        assert_eq!((X0, X1, X16), (0, 1, 0x10));
        assert_eq!(
            write_register("1c", PC, 0x1_0000_4000),
            "P20=0040000001000000;thread:1c;"
        );
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn session(script: bool, exchanges: Vec<(&str, &str)>) -> Result<()> {
        let (client, mut server) = tokio::io::duplex(4096);
        let exchanges: Vec<_> = exchanges
            .into_iter()
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .collect();
        let peer = tokio::spawn(async move {
            let mut hello = [0; 2];
            server.read_exact(&mut hello).await.unwrap();
            assert_eq!(&hello, b"++");
            let mut exchanges = exchanges.into_iter().peekable();
            let mut replies = String::new();
            let mut count = 0;
            while let Some((body, response)) = exchanges.next() {
                let expected = packet(&body);
                let mut received = vec![0; expected.len()];
                server.read_exact(&mut received).await.unwrap();
                assert_eq!(received, expected.as_bytes());
                if body.starts_with('Q') {
                    server.write_all(b"+").await.unwrap();
                }
                if response == "late" {
                    server.write_all(replies.as_bytes()).await.unwrap();
                    replies.clear();
                    server.write_all(b"$O").await.unwrap();
                    tokio::time::sleep(Duration::from_secs(31)).await;
                    server.write_all(b"K#9a").await.unwrap();
                } else {
                    replies.push_str(&packet(&response));
                }
                count += 1;
                // Withhold all replies until the whole window arrives.
                if body.starts_with('M')
                    && count < 16
                    && exchanges
                        .peek()
                        .is_some_and(|(next, _)| next.starts_with('M'))
                {
                    continue;
                }
                server.write_all(replies.as_bytes()).await.unwrap();
                count = 0;
                replies.clear();
                if body.starts_with('Q') {
                    assert_eq!(server.read_u8().await.unwrap(), b'+');
                }
            }
        });
        let mut debugger = Debugger::new(Box::new(client));
        let result = attach(
            &mut debugger,
            42,
            script,
            &|_| {},
            Instant::now() + Duration::from_secs(30),
        )
        .await;
        drop(debugger);
        peer.await.unwrap();
        result
    }

    fn handshake() -> Vec<(&'static str, &'static str)> {
        vec![
            ("QSetDetachOnError:1", "OK"),
            ("QStartNoAckMode", "OK"),
            ("vAttach;2a", "T05thread:1;"),
        ]
    }

    // spec: IOS-JIT-2
    #[tokio::test]
    async fn older_ios_attaches_then_detaches_without_allocating() {
        let mut exchanges = handshake();
        exchanges.push(("D", "OK"));
        session(false, exchanges).await.unwrap();
    }

    async fn batch(failure: Option<&str>) -> Result<()> {
        let mut exchanges = handshake();
        exchanges.extend([
            ("qHostInfo", "addressing_bits:47;"),
            ("c", "T05thread:1;"),
            ("p20;thread:1;", "0010000000000000"),
            ("m1000,4", "a0013ed4"),
            ("p10;thread:1;", "0100000000000000"),
            ("P20=0410000000000000;thread:1;", "OK"),
            ("p0;thread:1;", "0000000000000000"),
            ("p1;thread:1;", "0100040000000000"),
            ("_M40001,rx", "100000000"),
        ]);
        let writes: Vec<_> = (0..17u64)
            .map(|i| format!("M{:x},1:00", 0x1_0000_0000 + i * PAGE))
            .collect();
        for (index, body) in writes[..16].iter().enumerate() {
            exchanges.push((
                body,
                if index == 7 {
                    failure.unwrap_or("OK")
                } else {
                    "OK"
                },
            ));
        }
        if failure.is_none() {
            exchanges.extend([
                (writes[16].as_str(), "OK"),
                ("P0=0000000001000000;thread:1;", "OK"),
                ("c", "T05thread:1;"),
                ("p20;thread:1;", "0020000000000000"),
                ("m2000,4", "a0013ed4"),
                ("p10;thread:1;", "0000000000000000"),
                ("P20=0420000000000000;thread:1;", "OK"),
            ]);
        }
        exchanges.push(("D", "OK"));
        session(true, exchanges).await
    }

    // spec: IOS-JIT-1, IOS-JIT-2
    #[tokio::test(start_paused = true)]
    async fn universal_call_allocates_touches_each_page_and_detaches() {
        batch(None).await.unwrap();
    }

    // spec: IOS-JIT-2
    #[tokio::test(start_paused = true)]
    async fn error_drains_the_batch_before_detach() {
        assert!(
            batch(Some("E09"))
                .await
                .unwrap_err()
                .to_string()
                .contains("E09")
        );
    }

    // spec: IOS-JIT-2
    #[tokio::test(start_paused = true)]
    async fn deadline_during_a_reply_drains_then_detaches() {
        assert!(
            batch(Some("late"))
                .await
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
    }

    // spec: IOS-JIT-2
    #[tokio::test(start_paused = true)]
    async fn cancelled_window_send_cannot_acknowledge_detach() {
        // Only the first packet fits. Its OK remains unread even after D.
        let first = packet("M10000,1:00");
        let (client, mut peer) = tokio::io::duplex(first.len());
        let mut debugger = Debugger::new(Box::new(client));
        debugger.set_ack_mode(false);
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut session = Session {
            debugger: &mut debugger,
            deadline,
            pending: 0,
            sending: false,
        };
        assert!(
            timeout_at(deadline, session.prepare(0x10000, PAGE * 16))
                .await
                .is_err()
        );
        assert_eq!(session.pending, 16);
        assert!(session.sending);
        let mut received = vec![0; first.len()];
        peer.read_exact(&mut received).await.unwrap();
        assert_eq!(received, first.as_bytes());
        peer.write_all(packet("OK").as_bytes()).await.unwrap();
        assert!(session.detach().await.is_err());
        let mut received = vec![0; packet("D").len()];
        peer.read_exact(&mut received).await.unwrap();
        assert_eq!(received, packet("D").as_bytes());
        assert_eq!(
            debugger.read_response().await.unwrap().as_deref(),
            Some("OK")
        );
    }

    // spec: IOS-JIT-2
    #[tokio::test]
    async fn negotiation_failures_prevent_attach() {
        for index in 0..2 {
            let mut exchanges = handshake();
            exchanges.truncate(index + 1);
            exchanges[index].1 = "";
            assert!(session(false, exchanges).await.is_err());
        }
    }

    // spec: IOS-JIT-2
    #[tokio::test]
    async fn allocation_failure_detaches_and_reports_failure() {
        let mut exchanges = handshake();
        exchanges.extend([
            ("qHostInfo", "addressing_bits:47;"),
            ("c", "T05thread:1;"),
            ("p20;thread:1;", "0010000000000000"),
            ("m1000,4", "a0013ed4"),
            ("p10;thread:1;", "0100000000000000"),
            ("P20=0410000000000000;thread:1;", "OK"),
            ("p0;thread:1;", "0000000000000000"),
            ("p1;thread:1;", "0040000000000000"),
            ("_M4000,rx", "E09"),
            ("P0=0000000000000000;thread:1;", "OK"),
            // Player gives up and detaches; helper surfaces the allocation error.
            ("c", "T05thread:1;"),
            ("p20;thread:1;", "0020000000000000"),
            ("m2000,4", "a0013ed4"),
            ("p10;thread:1;", "0000000000000000"),
            ("P20=0420000000000000;thread:1;", "OK"),
            ("D", "OK"),
        ]);
        assert!(
            session(true, exchanges)
                .await
                .unwrap_err()
                .to_string()
                .contains("allocation failed")
        );
    }

    // spec: IOS-JIT-1, IOS-JIT-2
    #[tokio::test]
    async fn allocation_failure_allows_stepping_down_to_a_smaller_region() {
        let mut exchanges = handshake();
        exchanges.extend([
            ("qHostInfo", "addressing_bits:47;"),
            // First attempt (2 pages) fails with E09 -> helper writes x0=0 and stays attached.
            ("c", "T05thread:1;"),
            ("p20;thread:1;", "0010000000000000"),
            ("m1000,4", "a0013ed4"),
            ("p10;thread:1;", "0100000000000000"),
            ("P20=0410000000000000;thread:1;", "OK"),
            ("p0;thread:1;", "0000000000000000"),
            ("p1;thread:1;", "0080000000000000"),
            ("_M8000,rx", "E09"),
            ("P0=0000000000000000;thread:1;", "OK"),
            // Second attempt (1 page) succeeds, writes page, returns address, then detaches.
            ("c", "T05thread:1;"),
            ("p20;thread:1;", "0010000000000000"),
            ("m1000,4", "a0013ed4"),
            ("p10;thread:1;", "0100000000000000"),
            ("P20=0410000000000000;thread:1;", "OK"),
            ("p0;thread:1;", "0000000000000000"),
            ("p1;thread:1;", "0040000000000000"),
            ("_M4000,rx", "100000000"),
            ("M100000000,1:00", "OK"),
            ("P0=0000000001000000;thread:1;", "OK"),
            ("c", "T05thread:1;"),
            ("p20;thread:1;", "0020000000000000"),
            ("m2000,4", "a0013ed4"),
            ("p10;thread:1;", "0000000000000000"),
            ("P20=0420000000000000;thread:1;", "OK"),
            ("D", "OK"),
        ]);
        session(true, exchanges).await.unwrap();
    }

    // spec: IOS-JIT-2
    #[tokio::test]
    async fn unrelated_stop_passes_its_signal_to_the_player() {
        let mut exchanges = handshake();
        exchanges.extend([
            ("qHostInfo", "addressing_bits:47;"),
            ("c", "T0dthread:2;"),
            ("p20;thread:2;", "0010000000000000"),
            ("m1000,4", "00000000"),
            ("vCont;C0d:2", "T05thread:1;"),
            ("p20;thread:1;", "0020000000000000"),
            ("m2000,4", "a0013ed4"),
            ("p10;thread:1;", "0000000000000000"),
            ("P20=0420000000000000;thread:1;", "OK"),
            ("D", "OK"),
        ]);
        session(true, exchanges).await.unwrap();
    }
}
