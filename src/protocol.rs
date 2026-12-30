use crate::{
    image::{sha256, ValidatedImage, BLOCK, FLASH_SIZE, PAGE, WRITE_SIZE},
    session::Journal,
};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub trait Transport {
    /// Windows HidD_SetFeature provides a success boolean, not a transfer count.
    fn send_feature(&mut self, frame: &[u8]) -> Result<()>;
    fn get_feature(&mut self) -> Result<Vec<u8>>;
    /// Must normalize report ID 0 like HIDAPI, leaving exactly one marker byte.
    fn read_input(&mut self, timeout_ms: i32) -> Result<Vec<u8>>;
}

pub struct ReadOnly<T: Transport> {
    io: T,
    last: Option<u8>,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
    journal: Option<Journal>,
}

impl<T: Transport> ReadOnly<T> {
    pub fn new(
        io: T,
        timeout_ms: u64,
        cancel: Arc<AtomicBool>,
        journal: Option<Journal>,
    ) -> Result<Self> {
        ensure!(
            (100..=60000).contains(&timeout_ms),
            "Timeout must be within 100..60000 ms"
        );
        Ok(Self {
            io,
            last: None,
            timeout: Duration::from_millis(timeout_ms),
            cancel,
            journal,
        })
    }
    fn check_cancel(&self) -> Result<()> {
        ensure!(
            !self.cancel.load(Ordering::SeqCst),
            "Cancelled; no automatic recovery/reset"
        );
        Ok(())
    }
    fn event(&self, name: &str, fields: serde_json::Value) -> Result<()> {
        if let Some(log) = &self.journal {
            log.event(name, fields)?;
        }
        Ok(())
    }
    fn marker(&mut self, deadline: Instant) -> Result<u8> {
        loop {
            self.check_cancel()?;
            ensure!(
                Instant::now() < deadline,
                "Input completion-marker deadline expired"
            );
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 1000) as i32;
            let data = self.io.read_input(wait).context("HID input")?;
            ensure!(
                Instant::now() < deadline,
                "Input completion-marker deadline expired"
            );
            if data.is_empty() {
                continue;
            }
            ensure!(
                data.len() == 1,
                "Expected one completion byte; received {}",
                data.len()
            );
            return Ok(data[0]);
        }
    }
    fn wait_changed(&mut self) -> Result<()> {
        let old = self.last.context("Protocol not synchronized")?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let next = self.marker(deadline)?;
            if next != old {
                self.last = Some(next);
                self.event("completion", json!({"previous":old,"marker":next}))?;
                return Ok(());
            }
        }
    }
    // Private: only the separate Flash wrapper below can request destructive transfers.
    fn transfer(&mut self, payload: &[u8], event: &str, fields: serde_json::Value) -> Result<()> {
        self.check_cancel()?;
        ensure!(self.last.is_some(), "Protocol not synchronized");
        ensure!(
            !payload.is_empty() && payload.len() <= BLOCK,
            "Invalid payload length"
        );
        let mut frame = [0u8; BLOCK + 1];
        frame[1..1 + payload.len()].copy_from_slice(payload);
        self.event(&format!("{event}_attempt"), fields.clone())?;
        self.io
            .send_feature(&frame)
            .context("SetFeature failed; device/page state unknown, no automatic retry")?;
        self.wait_changed()?;
        self.event(&format!("{event}_completed"), fields)?;
        Ok(())
    }
    fn command(&mut self, command: &[u8]) -> Result<()> {
        let allowed = command == [1]
            || (command.len() == 2 && command[0] == 3)
            || (command.len() == 2 && command[0] == 6 && command[1] <= 1);
        ensure!(allowed, "Only read-only commands 01/03/06 allowed");
        self.transfer(command, "command", json!({"payload":command}))
    }
    fn feature(&mut self) -> Result<[u8; BLOCK]> {
        self.check_cancel()?;
        let data = self.io.get_feature().context("GetFeature")?;
        ensure!(
            data.len() == BLOCK + 1 && data[0] == 0,
            "Expected 65 GetFeature bytes including report ID 0; got {}. No guessing/padding.",
            data.len()
        );
        Ok(data[1..].try_into().expect("length checked"))
    }
    fn version(&mut self) -> Result<String> {
        self.command(&[1])?;
        self.check_cancel()?;
        let data = self
            .io
            .get_feature()
            .context("GetFeature bootloader version")?;
        // FUN_004153B0 consumes only major/minor. Real Valve bootloader replies
        // with two payload bytes (3 including ID), while some backends pad to 65.
        // This does NOT relax the separate, exact 64-byte Flash-block reader.
        ensure!(
            matches!(data.len(), 3 | 65) && data[0] == 0,
            "Expected version reply of 3 or 65 API bytes including report ID 0; got {}",
            data.len()
        );
        let version = format!("{}.{}", data[1], data[2]);
        self.event(
            "version_reply",
            json!({"api_bytes":data.len(),"version":version}),
        )?;
        Ok(version)
    }
    pub fn synchronize(&mut self) -> Result<String> {
        self.last = None;
        for _ in 0..2 {
            self.last = Some(self.marker(Instant::now() + self.timeout)?);
        }
        let mut first = None;
        for _ in 0..8 {
            let version = self.version()?;
            if let Some(v) = &first {
                ensure!(v == &version, "Unstable bootloader version replies");
            } else {
                first = Some(version);
            }
        }
        Ok(first.expect("eight versions queried"))
    }
    pub fn read_block(&mut self, index: usize) -> Result<[u8; BLOCK]> {
        ensure!(
            index < FLASH_SIZE / BLOCK,
            "Block must be 0..511; higher addresses alias"
        );
        self.command(&[6, ((index >> 8) & 1) as u8])?;
        self.command(&[3, (index & 255) as u8])?;
        self.feature()
    }
}

pub struct Flash<T: Transport> {
    pub read: ReadOnly<T>,
    verified: bool,
}
impl<T: Transport> Flash<T> {
    pub fn new(read: ReadOnly<T>) -> Self {
        Self {
            read,
            verified: false,
        }
    }
    pub fn verified(&self) -> bool {
        self.verified
    }
    fn init_page(&mut self, page: usize) -> Result<()> {
        ensure!(
            page < WRITE_SIZE / PAGE,
            "Refusing write outside pages 0..37"
        );
        self.verified = false;
        self.read
            .transfer(&[2, page as u8], "flash_init", json!({"page":page}))
    }
    fn read_page(&mut self, page: usize) -> Result<Vec<u8>> {
        ensure!(page < WRITE_SIZE / PAGE, "Page must be 0..37");
        let mut bytes = Vec::with_capacity(PAGE);
        for n in 0..8 {
            bytes.extend_from_slice(&self.read.read_block(page * 8 + n)?);
        }
        Ok(bytes)
    }
    fn program_page(&mut self, page: usize, expected: &[u8]) -> Result<bool> {
        ensure!(expected.len() == PAGE, "Expected a 512-byte page");
        if self.read_page(page)? == expected {
            self.read.event("page_skipped", json!({"page":page}))?;
            return Ok(false);
        }
        self.init_page(page)?;
        for (block, data) in expected.as_chunks::<BLOCK>().0.iter().enumerate() {
            self.read
                .transfer(data, "flash_data", json!({"page":page,"block":block}))?;
        }
        ensure!(
            self.read_page(page)? == expected,
            "Readback mismatch on page {page}; no automatic recovery"
        );
        self.read.event("page_verified", json!({"page":page}))?;
        Ok(true)
    }
    fn safety_jump(&mut self) -> Result<()> {
        if self.read.read_block(0)?[..3] == [2, 0x78, 0] {
            return Ok(());
        }
        let mut page = [0xff; PAGE];
        page[..3].copy_from_slice(&[2, 0x78, 0]);
        // Bootloader 19.0 consumes exactly eight data frames after init.
        // Do not issue reads while the remaining frames are still pending.
        self.program_page(0, &page)?;
        Ok(())
    }
    pub fn program_image(&mut self, image: &ValidatedImage) -> Result<Vec<usize>> {
        self.verified = false;
        let bytes = image.bytes();
        let mut programmed = Vec::new();
        for page in 2..38 {
            eprintln!("program/verify page {page}/37");
            if self.program_page(page, &bytes[page * PAGE..(page + 1) * PAGE])? {
                programmed.push(page);
            }
        }
        self.safety_jump()?;
        for page in [1, 0] {
            eprintln!("program/verify page {page}/37");
            if self.program_page(page, &bytes[page * PAGE..(page + 1) * PAGE])? {
                programmed.push(page);
            }
        }
        let mut actual = Vec::with_capacity(WRITE_SIZE);
        for n in 0..WRITE_SIZE / BLOCK {
            actual.extend_from_slice(&self.read.read_block(n)?);
        }
        ensure!(
            actual == bytes,
            "Final full-range verification failed; no automatic reset/recovery"
        );
        self.read.event(
            "application_range_verified",
            json!({"bytes":WRITE_SIZE,"sha256":sha256(&actual)}),
        )?;
        self.verified = true;
        Ok(programmed)
    }
    pub fn reset_after_verified(&mut self) -> Result<()> {
        ensure!(
            self.verified,
            "Refusing reset before complete image verification"
        );
        self.read
            .transfer(b"\x07RST", "application_reset", json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    struct Fake {
        memory: Vec<u8>,
        queue: VecDeque<u8>,
        marker: u8,
        half: usize,
        command: Vec<u8>,
        pending: Option<(usize, usize)>,
        erases: Vec<usize>,
        resets: usize,
        corrupt: bool,
        fail_write: bool,
        bad_feature: Option<usize>,
        duplicate: bool,
    }
    impl Fake {
        fn new() -> Self {
            Self {
                memory: (0..FLASH_SIZE).map(|n| (n * 7 + n / 64) as u8).collect(),
                queue: [10, 11].into(),
                marker: 11,
                half: 0,
                command: vec![],
                pending: None,
                erases: vec![],
                resets: 0,
                corrupt: false,
                fail_write: false,
                bad_feature: None,
                duplicate: false,
            }
        }
        fn ack(&mut self) {
            if self.duplicate {
                self.queue.push_back(self.marker);
            }
            self.marker = self.marker.wrapping_add(1);
            self.queue.push_back(self.marker);
        }
    }
    impl Transport for Fake {
        fn send_feature(&mut self, frame: &[u8]) -> Result<()> {
            ensure!(frame.len() == 65 && frame[0] == 0, "Bad frame");
            let p = &frame[1..];
            if let Some((page, block)) = self.pending {
                ensure!(!self.fail_write, "Injected write failure");
                let at = page * PAGE + block * BLOCK;
                self.memory[at..at + BLOCK].copy_from_slice(p);
                if block == 7 {
                    self.pending = None;
                    if self.corrupt {
                        self.memory[page * PAGE] ^= 1;
                    }
                } else {
                    self.pending = Some((page, block + 1));
                }
            } else if p.starts_with(b"\x07RST") {
                self.resets += 1;
            } else if p[0] == 2 {
                let page = p[1] as usize;
                ensure!(page < 38, "High write");
                self.erases.push(page);
                self.memory[page * PAGE..(page + 1) * PAGE].fill(0xff);
                self.pending = Some((page, 0));
            } else {
                ensure!([1, 3, 6].contains(&p[0]), "Unexpected opcode");
                self.command = p[..if p[0] == 1 { 1 } else { 2 }].to_vec();
                if p[0] == 6 {
                    self.half = p[1] as usize;
                }
            }
            self.ack();
            Ok(())
        }
        fn get_feature(&mut self) -> Result<Vec<u8>> {
            if let Some(n) = self.bad_feature {
                return Ok(vec![0; n]);
            }
            let mut data = vec![0; 65];
            if self.command == [1] {
                data[1] = 19;
            } else {
                let at = (self.half * 256 + self.command[1] as usize) * BLOCK;
                data[1..].copy_from_slice(&self.memory[at..at + BLOCK]);
            }
            Ok(data)
        }
        fn read_input(&mut self, timeout: i32) -> Result<Vec<u8>> {
            if let Some(value) = self.queue.pop_front() {
                Ok(vec![value])
            } else {
                std::thread::sleep(Duration::from_millis(timeout as u64));
                Ok(vec![])
            }
        }
    }
    fn reader(fake: Fake) -> ReadOnly<Fake> {
        ReadOnly::new(fake, 100, Arc::new(AtomicBool::new(false)), None).unwrap()
    }
    #[test]
    fn sync_and_boundaries() {
        let mut r = reader(Fake::new());
        assert_eq!(r.synchronize().unwrap(), "19.0");
        for n in [0, 255, 256, 480, 511] {
            let expected = r.io.memory[n * 64..(n + 1) * 64].to_vec();
            assert_eq!(r.read_block(n).unwrap().as_slice(), expected);
        }
        assert!(r.read_block(512).is_err());
        assert!(r.io.erases.is_empty());
    }
    #[test]
    fn whitelist() {
        let mut r = reader(Fake::new());
        r.synchronize().unwrap();
        for c in [&[2, 0][..], &[5], b"\x07RST", &[6, 2], &[]] {
            assert!(r.command(c).is_err());
        }
        assert!(r.io.erases.is_empty());
        assert_eq!(r.io.resets, 0);
    }
    #[test]
    fn feature_lengths_rejected() {
        for n in [0, 1, 2, 4, 64, 66] {
            let mut f = Fake::new();
            f.bad_feature = Some(n);
            assert!(reader(f).synchronize().is_err());
        }
    }
    #[test]
    fn short_version_reply_is_valid_but_not_a_flash_block() {
        let mut fake = Fake::new();
        fake.bad_feature = Some(3);
        let mut r = reader(fake);
        assert_eq!(r.synchronize().unwrap(), "0.0");
        assert!(r.read_block(0).is_err());
        assert!(r.io.erases.is_empty());
    }
    #[test]
    fn version_reply_requires_report_id_zero() {
        struct WrongId(Fake);
        impl Transport for WrongId {
            fn send_feature(&mut self, f: &[u8]) -> Result<()> {
                self.0.send_feature(f)
            }
            fn get_feature(&mut self) -> Result<Vec<u8>> {
                Ok(vec![1, 19, 0])
            }
            fn read_input(&mut self, t: i32) -> Result<Vec<u8>> {
                self.0.read_input(t)
            }
        }
        let mut r = ReadOnly::new(
            WrongId(Fake::new()),
            100,
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .unwrap();
        assert!(r.synchronize().is_err());
    }
    #[test]
    fn cancelled_before_send() {
        let mut r = reader(Fake::new());
        r.cancel.store(true, Ordering::SeqCst);
        assert!(r.synchronize().is_err());
        assert!(r.io.erases.is_empty());
    }
    #[test]
    fn unsynchronized_rejected() {
        assert!(reader(Fake::new()).read_block(0).is_err());
    }
    #[test]
    fn absent_marker_timeout() {
        let mut f = Fake::new();
        f.queue.clear();
        assert!(reader(f).synchronize().is_err());
    }
    #[test]
    fn duplicate_and_wrap_markers() {
        let mut f = Fake::new();
        f.marker = 255;
        f.queue = [254, 255].into();
        f.duplicate = true;
        let mut r = reader(f);
        assert_eq!(r.synchronize().unwrap(), "19.0");
        assert_eq!(r.last, Some(7));
    }
    #[test]
    fn flash_roundtrip_order_and_preservation() {
        let mut r = reader(Fake::new());
        r.synchronize().unwrap();
        let original = r.io.memory.clone();
        let mut f = Flash::new(r);
        let image = ValidatedImage::fixture();
        f.program_image(&image).unwrap();
        assert!(f.verified());
        assert_eq!(&f.read.io.memory[..WRITE_SIZE], image.bytes());
        assert_eq!(f.read.io.memory[WRITE_SIZE..], original[WRITE_SIZE..]);
        let mut order: Vec<_> = (2..38).collect();
        order.extend([0, 1, 0]);
        assert_eq!(f.read.io.erases, order);
        f.reset_after_verified().unwrap();
        assert_eq!(f.read.io.resets, 1);
    }
    #[test]
    fn safety_jump_already_present() {
        let mut fake = Fake::new();
        fake.memory[..3].copy_from_slice(&[2, 0x78, 0]);
        let mut r = reader(fake);
        r.synchronize().unwrap();
        let mut f = Flash::new(r);
        f.program_image(&ValidatedImage::fixture()).unwrap();
        let mut order: Vec<_> = (2..38).collect();
        order.extend([1, 0]);
        assert_eq!(f.read.io.erases, order);
    }
    #[test]
    fn safety_jump_finishes_all_eight_blocks_before_read() {
        let mut r = reader(Fake::new());
        r.synchronize().unwrap();
        let mut f = Flash::new(r);
        f.safety_jump().unwrap();
        assert_eq!(f.read.io.pending, None);
        assert_eq!(&f.read.io.memory[..3], &[2, 0x78, 0]);
        assert!(f.read.io.memory[3..PAGE].iter().all(|&b| b == 0xff));
        assert_eq!(f.read.io.erases, [0]);
    }
    #[test]
    fn mismatch_stops_no_reset() {
        let mut fake = Fake::new();
        fake.corrupt = true;
        let mut r = reader(fake);
        r.synchronize().unwrap();
        let mut f = Flash::new(r);
        assert!(f.program_image(&ValidatedImage::fixture()).is_err());
        assert!(!f.verified());
        assert_eq!(f.read.io.erases, [2]);
        assert!(f.reset_after_verified().is_err());
    }
    #[test]
    fn write_failure_no_retry() {
        let mut fake = Fake::new();
        fake.fail_write = true;
        let mut r = reader(fake);
        r.synchronize().unwrap();
        let mut f = Flash::new(r);
        assert!(f.program_image(&ValidatedImage::fixture()).is_err());
        assert_eq!(f.read.io.erases, [2]);
        assert_eq!(f.read.io.resets, 0);
    }
    #[test]
    fn page_limits_and_reset_gate() {
        let mut f = Flash::new(reader(Fake::new()));
        assert!(f.init_page(38).is_err());
        assert!(f.program_page(0, &[0; 64]).is_err());
        assert!(f.reset_after_verified().is_err());
    }
    #[test]
    fn matching_page_skipped() {
        let mut r = reader(Fake::new());
        r.synchronize().unwrap();
        let expected = r.io.memory[1024..1536].to_vec();
        let mut f = Flash::new(r);
        assert!(!f.program_page(2, &expected).unwrap());
        assert!(f.read.io.erases.is_empty());
    }
}
