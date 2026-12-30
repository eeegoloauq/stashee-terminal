//! The TinyASR model pack on disk: a pinned manifest (names, sizes,
//! sha256), and a downloader that fetches and unpacks it once — with
//! the user's consent, never from a package. Downloads run through a
//! `curl` subprocess and unpack through `gzip` (same thin-client
//! pattern as capture); progress is the byte count on disk, so the UI
//! just polls [`downloaded_bytes`].

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};

/// Directory name under the frontend's models dir.
pub const DIR_NAME: &str = "tinyasr-en-ru-uk";

pub const ASR_FILE: &str = "en-ru-uk.tzf";
pub const VAD_FILE: &str = "silero_vad.onnx";
pub const LID_FILE: &str = "tinylid.bin";

const BASE_URL: &str = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models";

pub struct ModelFile {
    /// Uncompressed filename stored on disk.
    pub name: &'static str,
    /// Compressed filename fetched from [`BASE_URL`].
    pub remote: &'static str,
    /// Compressed download size in bytes (also the progress denominator).
    pub download_size: u64,
    /// Expected uncompressed size on disk in bytes.
    pub disk_size: u64,
    /// SHA-256 of the compressed download.
    sha256: &'static str,
}

/// Pinned to official `TelegramMessenger/TinyASR` (Apache-2.0); hashes
/// are Hugging Face's LFS SHA-256 checksums.
pub const FILES: &[ModelFile] = &[
    ModelFile {
        name: ASR_FILE,
        remote: "en-ru-uk.tzf.gz",
        download_size: 33_400_935,
        disk_size: 38_257_705,
        sha256: "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53",
    },
    ModelFile {
        name: VAD_FILE,
        remote: "silero_vad.onnx.gz",
        download_size: 1_936_861,
        disk_size: 2_204_103,
        sha256: "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13",
    },
    ModelFile {
        name: LID_FILE,
        remote: "tinylid.bin.gz",
        download_size: 3_877_996,
        disk_size: 4_443_098,
        sha256: "40237963d6012b31ac8a62a3efe887f0a1a1a07ed6dd99bf0b3e48b739029876",
    },
];

#[must_use]
pub fn total_bytes() -> u64 {
    FILES.iter().map(|file| file.download_size).sum()
}

/// Every file present at its exact uncompressed manifest size.
#[must_use]
pub fn is_complete(dir: &Path) -> bool {
    FILES.iter().all(|file| {
        dir.join(file.name)
            .metadata()
            .is_ok_and(|meta| meta.len() == file.disk_size)
    })
}

/// Bytes downloaded so far, finished files and the in-flight
/// `.gz.part` alike — the UI's progress numerator.
#[must_use]
pub fn downloaded_bytes(dir: &Path) -> u64 {
    FILES
        .iter()
        .map(|file| {
            if dir
                .join(file.name)
                .metadata()
                .is_ok_and(|meta| meta.len() == file.disk_size)
            {
                return file.download_size;
            }
            dir.join(format!("{}.gz.part", file.name))
                .metadata()
                .map_or(0, |meta| meta.len().min(file.download_size))
        })
        .sum()
}

#[derive(Clone, Debug)]
pub enum DownloadState {
    Running,
    Done,
    Failed(String),
}

/// A running model download. Files land as `.part`, are checksummed,
/// then renamed — a crash mid-download never leaves a file that
/// passes [`is_complete`]. Dropping cancels.
pub struct Download {
    state: Arc<Mutex<DownloadState>>,
    current: Arc<Mutex<Option<Child>>>,
    cancelled: Arc<Mutex<bool>>,
}

impl Download {
    pub fn start(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let state = Arc::new(Mutex::new(DownloadState::Running));
        let current: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(Mutex::new(false));
        {
            let dir = dir.to_owned();
            let state = state.clone();
            let current = current.clone();
            let cancelled = cancelled.clone();
            std::thread::spawn(move || {
                let result = run(&dir, &current, &cancelled);
                if let Ok(mut state) = state.lock() {
                    *state = match result {
                        Ok(()) => DownloadState::Done,
                        Err(err) => DownloadState::Failed(format!("{err:#}")),
                    };
                }
            });
        }
        Ok(Self {
            state,
            current,
            cancelled,
        })
    }

    #[must_use]
    pub fn state(&self) -> DownloadState {
        self.state
            .lock()
            .map(|state| state.clone())
            .unwrap_or(DownloadState::Failed("download state poisoned".to_owned()))
    }

    fn cancel(&self) {
        if let Ok(mut cancelled) = self.cancelled.lock() {
            *cancelled = true;
        }
        if let Ok(mut current) = self.current.lock()
            && let Some(child) = current.as_mut()
        {
            let _ = child.kill();
        }
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run(dir: &Path, current: &Mutex<Option<Child>>, cancelled: &Mutex<bool>) -> Result<()> {
    for file in FILES {
        let dest = dir.join(file.name);
        if dest
            .metadata()
            .is_ok_and(|meta| meta.len() == file.disk_size)
        {
            continue; // resumed download: this one already landed
        }
        let part = dir.join(format!("{}.gz.part", file.name));
        fetch(&format!("{BASE_URL}/{}", file.remote), &part, current)?;
        if cancelled.lock().is_ok_and(|flag| *flag) {
            let _ = std::fs::remove_file(&part);
            bail!("cancelled");
        }
        verify(&part, file)?;
        let unpacked = dir.join(format!("{}.unpacked.part", file.name));
        if let Err(err) = unpack(&part, &unpacked, file) {
            let _ = std::fs::remove_file(&unpacked);
            return Err(err);
        }
        std::fs::rename(&unpacked, &dest)
            .with_context(|| format!("moving {} into place", file.name))?;
        let _ = std::fs::remove_file(&part);
        tracing::info!("voice model: downloaded {}", file.name);
    }
    Ok(())
}

/// One file via curl, parked in `current` so `cancel` can kill it
/// mid-transfer. `-C -` resumes a partial `.part` from an earlier
/// attempt; the checksum still gates the rename.
fn fetch(url: &str, part: &Path, current: &Mutex<Option<Child>>) -> Result<()> {
    let child = Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "-C",
            "-",
        ])
        .arg("--output")
        .arg(part)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("running curl")?;
    match current.lock() {
        Ok(mut slot) => *slot = Some(child),
        Err(_) => bail!("download bookkeeping poisoned"),
    }
    loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let Ok(mut slot) = current.lock() else {
            bail!("download bookkeeping poisoned");
        };
        let Some(child) = slot.as_mut() else {
            bail!("download cancelled");
        };
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                let mut child = slot.take().ok_or_else(|| anyhow!("download cancelled"))?;
                if status.success() {
                    return Ok(());
                }
                let mut stderr = String::new();
                if let Some(pipe) = child.stderr.as_mut() {
                    use std::io::Read;
                    let _ = pipe.read_to_string(&mut stderr);
                }
                bail!("curl failed for {url}: {}", stderr.trim());
            }
            Err(err) => {
                let _ = slot.take();
                bail!("curl vanished: {err}");
            }
        }
    }
}

fn verify(path: &Path, file: &ModelFile) -> Result<()> {
    let size = path
        .metadata()
        .with_context(|| format!("checking {}", file.remote))?
        .len();
    if size != file.download_size {
        bail!(
            "{}: got {size} bytes, expected {}",
            file.remote,
            file.download_size
        );
    }
    let output = Command::new("sha256sum")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .context("running sha256sum")?;
    if !output.status.success() {
        bail!("sha256sum failed for {}", file.remote);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let digest = stdout.split_whitespace().next().unwrap_or_default();
    if digest != file.sha256 {
        bail!("{}: checksum mismatch — refusing the file", file.remote);
    }
    Ok(())
}

fn unpack(archive: &Path, dest: &Path, file: &ModelFile) -> Result<()> {
    let out =
        std::fs::File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let output = Command::new("gzip")
        .args(["-dc"])
        .arg(archive)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::piped())
        .output()
        .context("running gzip")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("gzip failed for {}: {}", file.remote, stderr.trim());
    }
    let size = dest
        .metadata()
        .with_context(|| format!("checking {}", file.name))?
        .len();
    if size != file.disk_size {
        bail!(
            "{}: unpacked {size} bytes, expected {}",
            file.name,
            file.disk_size
        );
    }
    Ok(())
}
