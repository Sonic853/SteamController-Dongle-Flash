use crate::image::{sha256, suspicious, validate_range, BLOCK};
use crate::protocol::{ReadOnly, Transport};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone)]
pub struct Journal(Arc<Mutex<File>>);
impl Journal {
    pub fn event(&self, name: &str, fields: Value) -> Result<()> {
        let mut file = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Journal lock poisoned"))?;
        serde_json::to_writer(
            &mut *file,
            &json!({"time_unix":now(),"event":name,"fields":fields}),
        )?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(())
    }
}

pub struct Session {
    pub dir: PathBuf,
    pub journal: Journal,
    pub metadata: Value,
}

impl Session {
    pub fn create(dir: &Path, metadata: Value) -> Result<Self> {
        fs::create_dir(dir).context("Output must be a NEW directory; its parent must exist")?;
        let log = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join("events.jsonl"))?;
        let session = Self {
            dir: dir.to_owned(),
            journal: Journal(Arc::new(Mutex::new(log))),
            metadata,
        };
        session.save()?;
        Ok(session)
    }
    pub fn save(&self) -> Result<()> {
        let temporary = self.dir.join("session.json.tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        serde_json::to_writer_pretty(&mut file, &self.metadata)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, self.dir.join("session.json"))?;
        Ok(())
    }
    pub fn failure(&mut self, error: &anyhow::Error, cancelled: bool) {
        self.metadata["status"] = json!(if cancelled { "interrupted" } else { "failed" });
        self.metadata["error"] = json!(format!("{error:#}"));
        self.metadata["finished_unix"] = json!(now());
        let _ = self
            .journal
            .event("failure", json!({"error":format!("{error:#}")}));
        if let Err(e) = self.save() {
            eprintln!("Cannot save failure metadata: {e:#}");
        }
    }
}

pub fn dump_pass<T: Transport>(
    read: &mut ReadOnly<T>,
    session: &Session,
    pass: u8,
    start: usize,
    length: usize,
) -> Result<Value> {
    validate_range(start, length)?;
    let partial = session.dir.join(format!("pass{pass}.bin.partial"));
    let name = format!("pass{pass}.bin");
    let final_path = session.dir.join(&name);
    ensure!(!final_path.exists(), "Refusing to overwrite {name}");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    let mut bytes = Vec::with_capacity(length);
    for address in (start..start + length).step_by(BLOCK) {
        let data = read.read_block(address / BLOCK)?;
        file.write_all(&data)?;
        file.flush()?;
        bytes.extend_from_slice(&data);
        session.journal.event(
            "block",
            json!({"pass_number":pass,"address":address,"sha256":sha256(&data)}),
        )?;
        if (address - start).is_multiple_of(0x800) {
            eprintln!("pass {pass}: 0x{address:04x}");
        }
    }
    file.sync_all()?;
    drop(file);
    // create_new avoids overwriting even if a destination appeared mid-session.
    let mut final_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&final_path)?;
    final_file.write_all(&bytes)?;
    final_file.sync_all()?;
    drop(final_file);
    ensure!(
        fs::read(&final_path)? == bytes,
        "Saved file verification failed"
    );
    fs::remove_file(partial)?; // Only our own completed partial file.
    Ok(json!({"file":name,"bytes":length,"sha256":sha256(&bytes),"suspicious":suspicious(&bytes)}))
}

pub fn compare_backups(session: &Session, reject_suspicious: bool) -> Result<()> {
    let one = fs::read(session.dir.join("pass1.bin"))?;
    let two = fs::read(session.dir.join("pass2.bin"))?;
    ensure!(
        one == two,
        "Two backup passes differ; no automatic retry/recovery"
    );
    ensure!(
        !reject_suspicious || suspicious(&one).is_empty(),
        "Suspicious backup; ALL Flash writes refused"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicBool, Ordering},
    };
    struct OwnedTemp(PathBuf);
    impl OwnedTemp {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let p = std::env::temp_dir()
                .join("opencode")
                .join(format!("watchman-rust-test-{}-{nonce}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for OwnedTemp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    struct Reader {
        queue: VecDeque<u8>,
        marker: u8,
        half: usize,
        block: usize,
        version: bool,
        reads: usize,
        fail_at: Option<usize>,
    }
    impl Reader {
        fn new() -> Self {
            Self {
                queue: [1, 2].into(),
                marker: 2,
                half: 0,
                block: 0,
                version: false,
                reads: 0,
                fail_at: None,
            }
        }
    }
    impl Transport for Reader {
        fn send_feature(&mut self, frame: &[u8]) -> Result<()> {
            ensure!(
                [1, 3, 6].contains(&frame[1]),
                "Session dump attempted a destructive command"
            );
            self.version = frame[1] == 1;
            if frame[1] == 6 {
                self.half = frame[2] as usize;
            }
            if frame[1] == 3 {
                self.block = self.half * 256 + frame[2] as usize;
            }
            self.marker = self.marker.wrapping_add(1);
            self.queue.push_back(self.marker);
            Ok(())
        }
        fn get_feature(&mut self) -> Result<Vec<u8>> {
            let mut data = vec![0; 65];
            if self.version {
                data[1] = 19;
            } else {
                ensure!(self.fail_at != Some(self.reads), "Injected read failure");
                self.reads += 1;
                for (n, b) in data[1..].iter_mut().enumerate() {
                    *b = (self.block * 64 + n) as u8;
                }
            }
            Ok(data)
        }
        fn read_input(&mut self, _: i32) -> Result<Vec<u8>> {
            Ok(vec![self.queue.pop_front().context("No fake marker")?])
        }
    }
    #[test]
    fn two_pass_save_compare_and_metadata_update() {
        let tmp = OwnedTemp::new();
        let mut session =
            Session::create(&tmp.0.join("backup"), json!({"status":"incomplete"})).unwrap();
        let mut read =
            ReadOnly::new(Reader::new(), 100, Arc::new(AtomicBool::new(false)), None).unwrap();
        read.synchronize().unwrap();
        for n in [1, 2] {
            let v = dump_pass(&mut read, &session, n, 0, 512).unwrap();
            assert_eq!(v["bytes"], 512);
        }
        compare_backups(&session, true).unwrap();
        session.metadata["status"] = json!("consistent_unverified");
        session.save().unwrap();
        let saved: Value =
            serde_json::from_slice(&fs::read(session.dir.join("session.json")).unwrap()).unwrap();
        assert_eq!(saved["status"], "consistent_unverified");
        assert!(Session::create(&session.dir, json!({})).is_err());
        assert!(dump_pass(&mut read, &session, 1, 0, 512).is_err());
    }
    #[test]
    fn failed_pass_keeps_partial() {
        let tmp = OwnedTemp::new();
        let session = Session::create(&tmp.0.join("backup"), json!({})).unwrap();
        let mut io = Reader::new();
        io.fail_at = Some(2);
        let mut read = ReadOnly::new(io, 100, Arc::new(AtomicBool::new(false)), None).unwrap();
        read.synchronize().unwrap();
        assert!(dump_pass(&mut read, &session, 1, 0, 512).is_err());
        assert_eq!(
            fs::metadata(session.dir.join("pass1.bin.partial"))
                .unwrap()
                .len(),
            128
        );
        assert!(!session.dir.join("pass1.bin").exists());
    }
    #[test]
    fn suspicious_and_different_backups_refused() {
        let tmp = OwnedTemp::new();
        let session = Session::create(&tmp.0.join("backup"), json!({})).unwrap();
        for n in [1, 2] {
            fs::write(session.dir.join(format!("pass{n}.bin")), vec![0xff; 512]).unwrap();
        }
        assert!(compare_backups(&session, true).is_err());
        assert!(compare_backups(&session, false).is_ok());
        fs::write(session.dir.join("pass2.bin"), vec![0; 512]).unwrap();
        assert!(compare_backups(&session, false).is_err());
    }
    #[test]
    fn cancellation_retains_failure_metadata() {
        let tmp = OwnedTemp::new();
        let mut session = Session::create(&tmp.0.join("backup"), json!({})).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let mut read = ReadOnly::new(Reader::new(), 100, flag.clone(), None).unwrap();
        read.synchronize().unwrap();
        flag.store(true, Ordering::SeqCst);
        let e = dump_pass(&mut read, &session, 1, 0, 512).unwrap_err();
        session.failure(&e, true);
        assert_eq!(session.metadata["status"], "interrupted");
        assert!(!session.dir.join("pass1.bin").exists());
    }
}
