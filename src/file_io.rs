use crate::models::OnCompleteAction;
use anyhow::{Context, Result};
use md5::Md5;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// Multi-algorithm integrity digest computed in a single streaming disk pass.
#[derive(Debug, Clone)]
pub struct FileHashes {
    pub sha256: String,
    pub md5: String,
    pub crc32: String,
}

/// Positioned random-access file writer eliminating IDM's post-download part merging.
#[derive(Clone)]
pub struct RandomAccessPartFile {
    file: Arc<File>,
}

impl RandomAccessPartFile {
    /// Opens or creates the `.velox.part` backing file and pre-allocates `total_size` when known.
    pub fn open_or_create(part_path: &Path, total_size: Option<u64>) -> Result<Self> {
        if let Some(parent) = part_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create download dir {}", parent.display()))?;
        }

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(part_path)
            .with_context(|| format!("failed to open part file {}", part_path.display()))?;

        if let Some(size) = total_size {
            let existing_len = file.metadata()?.len();
            if existing_len < size {
                file.set_len(size).with_context(|| {
                    format!(
                        "failed to pre-allocate {} bytes for {}",
                        size,
                        part_path.display()
                    )
                })?;
            }
        }

        Ok(Self {
            file: Arc::new(file),
        })
    }

    /// Writes the entire slice starting at exact file `offset`.
    pub fn write_all_at(&self, mut offset: u64, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let written = write_at_raw(&self.file, offset, data)?;
            if written == 0 {
                anyhow::bail!("zero-byte write at offset {}", offset);
            }
            offset += written as u64;
            data = &data[written..];
        }
        Ok(())
    }

    pub fn flush_all(&self) -> Result<()> {
        self.file.sync_data().context("failed to sync part file")
    }
}

#[cfg(windows)]
fn write_at_raw(file: &File, offset: u64, buf: &[u8]) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_write(buf, offset)
}

#[cfg(unix)]
fn write_at_raw(file: &File, offset: u64, buf: &[u8]) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(buf, offset)
}

#[cfg(not(any(windows, unix)))]
fn write_at_raw(_file: &File, _offset: u64, _buf: &[u8]) -> std::io::Result<usize> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "positioned file I/O requires Windows or Unix",
    ))
}

/// Atomically renames `<part_path>` to `<final_path>`, deduplicating collisions when `!overwrite`.
pub fn finalize_part_file(part_path: &Path, final_path: &Path, overwrite: bool) -> Result<PathBuf> {
    let dest = if final_path.exists() && !overwrite {
        dedupe_filename(final_path)
    } else {
        final_path.to_path_buf()
    };

    if dest.exists() && overwrite {
        let _ = fs::remove_file(&dest);
    }

    fs::rename(part_path, &dest).with_context(|| {
        format!(
            "failed to finalize {} -> {}",
            part_path.display(),
            dest.display()
        )
    })?;
    Ok(dest)
}

/// Generates `<stem> (N).<ext>` if `<path>` already exists on disk.
pub fn dedupe_filename(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = path.extension().and_then(|e| e.to_str());

    for n in 1..10_000 {
        let candidate = match ext {
            Some(e) if !e.is_empty() => parent.join(format!("{} ({}).{}", stem, n, e)),
            _ => parent.join(format!("{} ({})", stem, n)),
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// Computes SHA-256, MD5, and CRC32 digests of a file in one single streaming pass.
pub fn compute_hashes(path: &Path) -> Result<FileHashes> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open {} for hashing", path.display()))?;
    file.seek(SeekFrom::Start(0))?;

    let mut sha = Sha256::new();
    let mut md5_h = Md5::new();
    let mut crc = crc32fast::Hasher::new();

    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        sha.update(slice);
        md5_h.update(slice);
        crc.update(slice);
    }

    Ok(FileHashes {
        sha256: hex::encode(sha.finalize()),
        md5: hex::encode(md5_h.finalize()),
        crc32: format!("{:08x}", crc.finalize()),
    })
}

/// Computes lowercase hex SHA-256 digest of a file.
pub fn compute_sha256(path: &Path) -> Result<String> {
    Ok(compute_hashes(path)?.sha256)
}

fn quiet_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Opens a completed download with the OS default handler (zero console flash).
pub fn open_file_native(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        quiet_command("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .spawn()
            .context("failed to launch default app")?;
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
    Ok(())
}

/// Reveals and selects a file inside Windows Explorer / desktop file manager.
pub fn reveal_in_explorer(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let arg = format!("/select,{}", path.display());
        quiet_command("explorer.exe")
            .arg(arg)
            .spawn()
            .context("failed to open Explorer")?;
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = path.parent() {
            let _ = Command::new("xdg-open").arg(parent).spawn();
        }
    }
    Ok(())
}

/// Runs an optional antivirus / post-download scanner template where `{file}` is replaced by file path.
pub fn run_antivirus_scan(cmd_template: &str, file_path: &Path) -> Result<String> {
    let trimmed = cmd_template.trim();
    if trimmed.is_empty() {
        return Ok("skipped".to_string());
    }
    let file_str = file_path.to_string_lossy();
    let rendered = if trimmed.contains("{file}") {
        trimmed.replace("{file}", &file_str)
    } else {
        format!("{} \"{}\"", trimmed, file_str)
    };

    #[cfg(windows)]
    let output = quiet_command("cmd").args(["/C", &rendered]).output()?;
    #[cfg(not(windows))]
    let output = Command::new("sh").args(["-c", &rendered]).output()?;

    if output.status.success() {
        Ok("Clean (exit 0)".to_string())
    } else {
        let code = output.status.code().unwrap_or(-1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        Ok(format!(
            "Scanner exit {}: {}",
            code,
            stderr.trim().chars().take(120).collect::<String>()
        ))
    }
}

/// Executes a configured queue completion power/app action cleanly.
pub fn execute_on_complete_action(action: OnCompleteAction) {
    match action {
        OnCompleteAction::None => {}
        OnCompleteAction::ExitApp => std::process::exit(0),
        #[cfg(windows)]
        OnCompleteAction::Sleep => {
            let _ = quiet_command("rundll32.exe")
                .args(["powrprof.dll,SetSuspendState", "0,1,0"])
                .spawn();
        }
        #[cfg(windows)]
        OnCompleteAction::Hibernate => {
            let _ = quiet_command("shutdown").args(["/h"]).spawn();
        }
        #[cfg(windows)]
        OnCompleteAction::Shutdown => {
            let _ = quiet_command("shutdown").args(["/s", "/t", "30"]).spawn();
        }
        #[cfg(not(windows))]
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_out_of_order_offset_writes_and_all_hashes() {
        let dir = std::env::temp_dir().join(format!("velox_io_test_{}", uuid::Uuid::new_v4()));
        let part = dir.join("sample.bin.velox.part");
        let target = dir.join("sample.bin");

        let writer = RandomAccessPartFile::open_or_create(&part, Some(10)).unwrap();
        writer.write_all_at(5, b"WORLD").unwrap();
        writer.write_all_at(0, b"HELLO").unwrap();
        writer.flush_all().unwrap();
        drop(writer);

        let dest = finalize_part_file(&part, &target, true).unwrap();
        let bytes = fs::read(&dest).unwrap();
        assert_eq!(&bytes, b"HELLOWORLD");

        let hashes = compute_hashes(&dest).unwrap();
        assert_eq!(hashes.sha256.len(), 64);
        assert_eq!(hashes.md5.len(), 32);
        assert_eq!(hashes.crc32.len(), 8);

        let _ = fs::remove_dir_all(&dir);
    }
}
