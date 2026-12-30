use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use hidapi::HidApi;
use serde_json::json;
use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use steamcontroller_dongle_flash::{
    device::{self, Info, NativeIo, MODE_WARNING},
    image::{self, ValidatedImage, WRITE_SIZE},
    protocol::{Flash, ReadOnly, Transport},
    session::{self, Session},
};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Back up and restore SteamController 2015 dongles. Mode entry and flashing can modify Flash; compatibility is limited."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Enumerate supported devices only; no Feature reports.
    List,
    /// Read selected bootloader twice; never auto-enter or program Flash.
    Dump {
        #[arg(long)]
        path_b64: String,
        #[arg(long)]
        output: PathBuf,
        #[arg(long,default_value="0",value_parser=number)]
        start: usize,
        #[arg(long,default_value="0x8000",value_parser=number)]
        length: usize,
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
    },
    /// DANGER: mode entry can ERASE PAGE 0. Never automatic.
    EnterBootloader {
        #[arg(long)]
        path_b64: String,
        #[arg(long)]
        confirm_mode_switch: bool,
        #[arg(long)]
        accept_flash_modification: bool,
        #[arg(long, default_value_t = 0.0)]
        wait_seconds: f64,
    },
    /// DESTRUCTIVE: backup, program only the pinned d0ggle.bin, then verify.
    FlashSteamController {
        #[arg(long)]
        path_b64: String,
        #[arg(long)]
        firmware: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        confirm_flash: bool,
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
        #[arg(long)]
        reset_after_verify: bool,
    },
    /// OFFLINE ONLY: validate firmware hash/vectors; no HID initialization.
    InspectFirmware {
        #[arg(long)]
        firmware: PathBuf,
    },
}
fn number(value: &str) -> std::result::Result<usize, String> {
    let result = if value.starts_with("0x") || value.starts_with("0X") {
        usize::from_str_radix(&value[2..], 16)
    } else {
        value.parse()
    };
    result.map_err(|_| "Expected unsigned decimal or 0x hexadecimal integer".into())
}
fn preflight(cli: &Cli) -> Result<Option<ValidatedImage>> {
    match &cli.command {
        Some(Command::EnterBootloader {
            path_b64,
            confirm_mode_switch,
            accept_flash_modification,
            wait_seconds,
        }) => {
            ensure!(
                *confirm_mode_switch,
                "--confirm-mode-switch required BEFORE HID access"
            );
            ensure!(
                *accept_flash_modification,
                "--accept-flash-modification required. {MODE_WARNING}"
            );
            ensure!(
                wait_seconds.is_finite() && (0.0..=300.0).contains(wait_seconds),
                "Wait must be finite within 0..300 seconds"
            );
            device::decode_path(path_b64)?;
        }
        Some(Command::Dump {
            path_b64,
            start,
            length,
            timeout_ms,
            ..
        }) => {
            device::decode_path(path_b64)?;
            image::validate_range(*start, *length)?;
            ensure!(
                (100..=60000).contains(timeout_ms),
                "Timeout must be 100..60000 ms"
            );
        }
        Some(Command::FlashSteamController {
            path_b64,
            firmware,
            confirm_flash,
            timeout_ms,
            ..
        }) => {
            ensure!(
                *confirm_flash,
                "--confirm-flash required BEFORE reading firmware or accessing HID"
            );
            device::decode_path(path_b64)?;
            ensure!(
                (100..=60000).contains(timeout_ms),
                "Timeout must be 100..60000 ms"
            );
            return Ok(Some(ValidatedImage::load(firmware)?));
        }
        Some(Command::InspectFirmware { firmware }) => {
            return Ok(Some(ValidatedImage::load(firmware)?))
        }
        _ => {}
    }
    Ok(None)
}
fn print_json(value: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn metadata(info: &Info, status: &str) -> serde_json::Value {
    json!({"tool":"steamcontroller-dongle-flash","tool_version":env!("CARGO_PKG_VERSION"),"started_unix":session::now(),"status":status,"device":info,
        "warning":"Compatibility is limited. Prior entry into bootloader may have erased/programmed page 0. No automatic recovery. Matching reads do not prove absence of read protection. Main Flash only, not InfoPage."})
}

fn run_dump(
    mut session: Session,
    mut read: ReadOnly<NativeIo>,
    start: usize,
    length: usize,
    cancel: Arc<AtomicBool>,
) -> Result<i32> {
    let result = (|| {
        session.metadata["bootloader_version"] = json!(read.synchronize()?);
        session.save()?;
        let mut passes = Vec::new();
        for n in [1, 2] {
            passes.push(session::dump_pass(&mut read, &session, n, start, length)?);
            session.metadata["passes"] = json!(passes);
            session.save()?;
        }
        session::compare_backups(&session, false)?;
        let suspicious = passes[0]["suspicious"]
            .as_array()
            .is_some_and(|a| !a.is_empty());
        session.metadata["status"] = json!(if suspicious {
            "consistent_but_suspicious"
        } else {
            "consistent_unverified"
        });
        session.metadata["finished_unix"] = json!(session::now());
        session.save()?;
        print_json(
            &json!({"output":session.dir,"status":session.metadata["status"],"sha256":passes[0]["sha256"],"bytes_per_pass":length,"suspicious":passes[0]["suspicious"]}),
        )?;
        Ok(if suspicious { 3 } else { 0 })
    })();
    if let Err(error) = &result {
        session.failure(error, cancel.load(Ordering::SeqCst));
    }
    result
}
fn run_flash(
    mut session: Session,
    mut flash: Flash<NativeIo>,
    image: ValidatedImage,
    reset: bool,
    cancel: Arc<AtomicBool>,
) -> Result<i32> {
    let result = (|| {
        session.metadata["bootloader_version"] = json!(flash.read.synchronize()?);
        session.save()?;
        let mut passes = Vec::new();
        for n in [1, 2] {
            passes.push(session::dump_pass(
                &mut flash.read,
                &session,
                n,
                0,
                WRITE_SIZE,
            )?);
            session.metadata["backup_passes"] = json!(passes);
            session.save()?;
        }
        session::compare_backups(&session, true)?;
        let backup = fs::read(session.dir.join("pass1.bin"))?;
        session.metadata["page0_already_bootloader_jump"] = json!(backup[..3] == [2, 0x78, 0]);
        session.metadata["status"] = json!("programming");
        session.save()?;
        eprintln!("DESTRUCTIVE: programming Steam Controller application; DO NOT disconnect power");
        session.metadata["programmed_pages"] = json!(flash.program_image(&image)?);
        session.metadata["verified"] = json!(flash.verified());
        session.metadata["status"] = json!("verified_no_reset");
        session.save()?;
        let mut code = 0;
        if reset {
            match flash.reset_after_verified() {
                Ok(()) => session.metadata["status"] = json!("verified_reset_sent"),
                Err(e) => {
                    session.metadata["status"] = json!("verified_reset_unconfirmed");
                    session.metadata["reset_error"] = json!(format!("{e:#}"));
                    code = 4;
                }
            }
        }
        session.metadata["finished_unix"] = json!(session::now());
        session.save()?;
        print_json(
            &json!({"output":session.dir,"status":session.metadata["status"],"verified":true,"padded_sha256":image::sha256(image.bytes()),
            "expected_application_pid":"1142","application_enumeration_verified":false,"warning":"Use list to inspect application enumeration; DO NOT re-enter bootloader to verify (page 0 may be erased)."}),
        )?;
        Ok(code)
    })();
    if let Err(error) = &result {
        session.metadata["verified"] = json!(flash.verified());
        session.failure(error, cancel.load(Ordering::SeqCst));
    }
    result
}

fn run(cli: Cli, cancel: Arc<AtomicBool>) -> Result<i32> {
    let image = preflight(&cli)?;
    if let Some(Command::InspectFirmware { .. }) = &cli.command {
        let validated = image.context("Missing validated image")?;
        print_json(
            &json!({"offline_only":true,"firmware_sha256":image::IMAGE_SHA256,"file_bytes":image::IMAGE_SIZE,"padded_bytes":WRITE_SIZE,
            "padded_sha256":image::sha256(validated.bytes()),"expected_application_pid":"1142","hardware_compatibility_verified":false}),
        )?;
        return Ok(0);
    }
    ensure!(
        !cancel.load(Ordering::SeqCst),
        "Cancelled before HID initialization"
    );
    let mut api = HidApi::new().context("Initialize Windows HID backend")?;
    let devices = device::enumerate(&mut api)?;
    match cli.command.unwrap_or(Command::List) {
        Command::List => {
            print_json(&json!(devices))?;
            Ok(0)
        }
        Command::Dump {
            path_b64,
            output,
            start,
            length,
            timeout_ms,
        } => {
            let info = device::select(&devices, &path_b64, true)?;
            let mut meta = metadata(&info, "incomplete");
            meta["start"] = json!(start);
            meta["length"] = json!(length);
            meta["passes"] = json!([]);
            let mut session = Session::create(&output, meta)?;
            // Opening/caps errors are recorded as well; no reports have been sent.
            let io = match NativeIo::open(&api, &info, 65) {
                Ok(io) => io,
                Err(e) => {
                    session.failure(&e, false);
                    return Err(e);
                }
            };
            let read = ReadOnly::new(
                io,
                timeout_ms,
                cancel.clone(),
                Some(session.journal.clone()),
            )?;
            run_dump(session, read, start, length, cancel)
        }
        Command::FlashSteamController {
            path_b64,
            output,
            firmware,
            timeout_ms,
            reset_after_verify,
            ..
        } => {
            let info = device::select(&devices, &path_b64, true)?;
            let mut meta = metadata(&info, "backing_up");
            meta["firmware"] = json!(firmware);
            meta["firmware_sha256"] = json!(image::IMAGE_SHA256);
            meta["write_range"] = json!([0, WRITE_SIZE - 1]);
            meta["backup_range"] = json!([0, WRITE_SIZE - 1]);
            meta["backup_passes"] = json!([]);
            meta["verified"] = json!(false);
            meta["backup_warning"]=json!("Affected range only; NOT whole-chip or pre-mode-entry backup. No automatic recovery.");
            let mut session = Session::create(&output, meta)?;
            let io = match NativeIo::open(&api, &info, 65) {
                Ok(io) => io,
                Err(e) => {
                    session.failure(&e, false);
                    return Err(e);
                }
            };
            let read = ReadOnly::new(
                io,
                timeout_ms,
                cancel.clone(),
                Some(session.journal.clone()),
            )?;
            run_flash(
                session,
                Flash::new(read),
                image.context("Missing validated image")?,
                reset_after_verify,
                cancel,
            )
        }
        Command::EnterBootloader {
            path_b64,
            wait_seconds,
            ..
        } => {
            let baseline = device::snapshot(&devices)?;
            let info = device::select(&devices, &path_b64, false)?;
            let expected = if info.pid == 0x1142 { 0x1042 } else { 0x1043 };
            let len = if info.pid == 0x1142 { 65 } else { 64 };
            eprintln!("WARNING: {MODE_WARNING}");
            let mut io = NativeIo::open(&api, &info, len)?;
            let mut frame = vec![0; len];
            frame[0] = if info.pid == 0x1142 { 0 } else { 255 };
            frame[1..7].copy_from_slice(b"\x90\x04zot!");
            ensure!(
                !cancel.load(Ordering::SeqCst),
                "Cancelled before mode switch"
            );
            io.send_feature(&frame)
                .context("Mode switch outcome UNKNOWN; never automatically resend")?;
            drop(io);
            if wait_seconds == 0.0 {
                print_json(
                    &json!({"status":"mode_message_sent","association_verified":false,"warning":MODE_WARNING,"next":"Run list and manually verify NEW bootloader path"}),
                )?;
                return Ok(0);
            }
            let deadline = Instant::now() + Duration::from_secs_f64(wait_seconds);
            let mut seen = BTreeSet::new();
            while Instant::now() < deadline {
                ensure!(
                    !cancel.load(Ordering::SeqCst),
                    "Cancelled after mode switch; outcome unknown, no reset retry"
                );
                let current = device::snapshot(&device::enumerate(&mut api)?)?;
                ensure!(
                    Instant::now() < deadline,
                    "Re-enumeration timeout; outcome unknown, no reset retry"
                );
                if let Some(info) =
                    device::candidate(&baseline, &current, &info.raw_path, expected, &mut seen)?
                {
                    print_json(
                        &json!({"status":"bootloader_candidate","association_verified":false,"candidate":info,"warning":MODE_WARNING,
                        "identity_warning":"Candidate only, NOT confirmed physical identity. Stock PID mapping is not invariant. Verify manually; no automatic dump/programming."}),
                    )?;
                    return Ok(0);
                }
                std::thread::sleep(
                    Duration::from_millis(100)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            anyhow::bail!("Re-enumeration timeout; do not blindly resend the mode-switch message")
        }
        Command::InspectFirmware { .. } => unreachable!("handled before HID initialization"),
    }
}

fn main() {
    let cli = Cli::parse();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    if let Err(error) = ctrlc::set_handler(move || {
        flag.store(true, Ordering::SeqCst);
    }) {
        eprintln!("ERROR: Cannot install cancellation handler: {error}");
        std::process::exit(2);
    }
    let code = match run(cli, cancel.clone()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("ERROR: {error:#}");
            if cancel.load(Ordering::SeqCst) {
                130
            } else {
                2
            }
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_confirmations_fail_before_backend() {
        for args in [
            vec!["tool", "enter-bootloader", "--path-b64", "eA=="],
            vec![
                "tool",
                "enter-bootloader",
                "--path-b64",
                "eA==",
                "--confirm-mode-switch",
            ],
            vec![
                "tool",
                "flash-steam-controller",
                "--path-b64",
                "eA==",
                "--firmware",
                "missing",
                "--output",
                "unused",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(preflight(&cli).is_err());
        }
    }
    #[test]
    fn hex_and_invalid_ranges() {
        assert_eq!(number("0x8000").unwrap(), 32768);
        assert!(number("-1").is_err());
        let cli = Cli::try_parse_from([
            "tool",
            "dump",
            "--path-b64",
            "eA==",
            "--output",
            "unused",
            "--length",
            "65",
        ])
        .unwrap();
        assert!(preflight(&cli).is_err());
    }
    #[test]
    fn mode_wait_limits() {
        for wait in ["NaN", "inf", "301"] {
            let cli = Cli::try_parse_from([
                "tool",
                "enter-bootloader",
                "--path-b64",
                "eA==",
                "--confirm-mode-switch",
                "--accept-flash-modification",
                "--wait-seconds",
                wait,
            ])
            .unwrap();
            assert!(preflight(&cli).is_err());
        }
    }
    #[test]
    fn default_command_is_none_then_list() {
        assert!(Cli::try_parse_from(["tool"]).unwrap().command.is_none());
    }
}
