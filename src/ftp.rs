use crate::file_io::{RandomAccessPartFile, compute_hashes, finalize_part_file};
use crate::limiter::TokenBucketLimiter;
use crate::models::{DownloadStatus, DownloadTask, SegmentState, SegmentStatus};
use anyhow::{Context, Result};
use chrono::Utc;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::Instant;
use url::Url;

/// Native async RFC 959 FTP downloader with `SIZE`, `PASV`, `REST` offset resume,
/// live rate limiting, and zero-merge `.velox.part` I/O (replaces IDM's `FTPConnection`).
pub async fn run_ftp_download(
    task: &mut DownloadTask,
    global_limiter: Arc<TokenBucketLimiter>,
    task_limiter: Arc<TokenBucketLimiter>,
    mut pause_rx: watch::Receiver<bool>,
    on_progress: impl Fn(&DownloadTask) + Send + Sync + 'static,
) -> Result<()> {
    let url = Url::parse(&task.url).context("invalid FTP URL")?;
    let host = url.host_str().context("FTP URL missing host")?;
    let port = url.port().unwrap_or(21);
    let remote_path = url.path();

    let user = task
        .username
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| (!url.username().is_empty()).then_some(url.username()))
        .unwrap_or("anonymous");
    let pass = task
        .password
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| url.password())
        .unwrap_or("velox@localhost");

    let ctrl_stream = TcpStream::connect((host, port))
        .await
        .with_context(|| format!("FTP connect failed to {}:{}", host, port))?;
    let (r, mut w) = ctrl_stream.into_split();
    let mut reader = BufReader::new(r);

    // Greeting 220
    let (code, msg) = read_ftp_reply(&mut reader).await?;
    if code != 220 {
        anyhow::bail!("unexpected FTP greeting {}: {}", code, msg);
    }

    send_cmd(&mut w, &format!("USER {}", user)).await?;
    let (ucode, umsg) = read_ftp_reply(&mut reader).await?;
    if ucode == 331 {
        send_cmd(&mut w, &format!("PASS {}", pass)).await?;
        let (pcode, pmsg) = read_ftp_reply(&mut reader).await?;
        if pcode != 230 {
            anyhow::bail!("FTP auth failed ({}): {}", pcode, pmsg);
        }
    } else if ucode != 230 {
        anyhow::bail!("FTP USER rejected ({}): {}", ucode, umsg);
    }

    // Binary transfer mode + optional UTF-8 filename negotiation (IDM FTP parity).
    send_cmd(&mut w, "TYPE I").await?;
    let _ = read_ftp_reply(&mut reader).await?;
    send_cmd(&mut w, "OPTS UTF8 ON").await?;
    let _ = read_ftp_reply(&mut reader).await?;

    let mut ftp_cmd_path = remote_path.to_string();
    send_cmd(&mut w, &format!("SIZE {}", ftp_cmd_path)).await?;
    let (mut scode, mut smsg) = read_ftp_reply(&mut reader).await?;
    if scode != 213 && remote_path.contains('/') {
        if let Some((dir, file_name)) = remote_path.rsplit_once('/') {
            let cwd_dir = if dir.is_empty() { "/" } else { dir };
            if !file_name.is_empty() {
                send_cmd(&mut w, &format!("CWD {}", cwd_dir)).await?;
                if let Ok((cw_code, _)) = read_ftp_reply(&mut reader).await {
                    if cw_code == 250 {
                        send_cmd(&mut w, &format!("SIZE {}", file_name)).await?;
                        if let Ok((sc2, sm2)) = read_ftp_reply(&mut reader).await {
                            scode = sc2;
                            smsg = sm2;
                            ftp_cmd_path = file_name.to_string();
                        }
                    }
                }
            }
        }
    }
    let total_size = if scode == 213 {
        smsg.split_whitespace()
            .last()
            .and_then(|s| s.parse::<u64>().ok())
    } else {
        task.total_bytes
    };
    task.total_bytes = total_size;

    let mut resume_offset = task
        .segments
        .first()
        .map(|s| s.downloaded)
        .unwrap_or(task.downloaded_bytes);

    // Check MDTM timestamp when resuming (FTP equivalent of HTTP If-Range).
    send_cmd(&mut w, &format!("MDTM {}", ftp_cmd_path)).await?;
    if let Ok((mcode, mmsg)) = read_ftp_reply(&mut reader).await {
        if mcode == 213 {
            let stamp = mmsg
                .split_whitespace()
                .last()
                .map(|s| format!("mdtm:{}", s));
            if let Some(new_stamp) = stamp {
                if let Some(ref prev_stamp) = task.last_modified {
                    if prev_stamp.starts_with("mdtm:") && prev_stamp != &new_stamp {
                        resume_offset = 0;
                    }
                }
                task.last_modified = Some(new_stamp);
            }
        }
    }

    // Open passive data channel (`PASV` with unroutable-IP fix, plus `EPSV` IPv6/NAT fallback).
    let (data_ip, data_port) = {
        send_cmd(&mut w, "PASV").await?;
        let (pasv_code, pasv_msg) = read_ftp_reply(&mut reader).await?;
        if pasv_code == 227 {
            let (raw_ip, port) = parse_pasv_addr(&pasv_msg, host)?;
            let eff_ip = if is_private_or_zero_ipv4(&raw_ip) && !is_private_or_zero_ipv4(host) {
                host.to_string()
            } else {
                raw_ip
            };
            (eff_ip, port)
        } else {
            send_cmd(&mut w, "EPSV").await?;
            let (epsv_code, epsv_msg) = read_ftp_reply(&mut reader).await?;
            if epsv_code != 229 {
                anyhow::bail!(
                    "FTP PASV ({}) & EPSV ({}) failed: {}",
                    pasv_code,
                    epsv_code,
                    epsv_msg
                );
            }
            (host.to_string(), parse_epsv_port(&epsv_msg)?)
        }
    };
    let mut data_stream = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        TcpStream::connect((data_ip.as_str(), data_port)),
    )
    .await
    .context("FTP data connect timed out")?
    .with_context(|| format!("FTP data connect failed to {}:{}", data_ip, data_port))?;

    let mut actual_offset = 0u64;
    if resume_offset > 0 {
        send_cmd(&mut w, &format!("REST {}", resume_offset)).await?;
        let (rcode, _) = read_ftp_reply(&mut reader).await?;
        if rcode == 350 {
            actual_offset = resume_offset;
            task.accept_ranges = true;
        }
    }

    send_cmd(&mut w, &format!("RETR {}", ftp_cmd_path)).await?;
    let (retr_code, retr_msg) = read_ftp_reply(&mut reader).await?;
    if retr_code != 150 && retr_code != 125 {
        anyhow::bail!("FTP RETR failed ({}): {}", retr_code, retr_msg);
    }

    let part_path = task.part_path();
    let part_file = RandomAccessPartFile::open_or_create(&part_path, total_size)?;

    task.status = DownloadStatus::Downloading;
    task.error = None;
    task.segments = vec![SegmentState {
        id: 0,
        start: 0,
        end: total_size.map(|s| s.saturating_sub(1)).unwrap_or(0),
        downloaded: actual_offset,
        status: SegmentStatus::Active,
        ewma_bps: 0.0,
        worker_id: Some(0),
        info: "Receiving data...".into(),
    }];
    on_progress(task);

    let mut buf = vec![0u8; 64 * 1024];
    let mut cursor = actual_offset;
    let mut last_tick = Instant::now();
    let mut tick_bytes = 0u64;

    loop {
        if *pause_rx.borrow() {
            let _ = send_cmd(&mut w, "ABOR").await;
            break;
        }

        let read_res = tokio::select! {
            _ = pause_rx.changed() => {
                let _ = send_cmd(&mut w, "ABOR").await;
                break;
            }
            timed = tokio::time::timeout(
                std::time::Duration::from_secs(45),
                data_stream.read(&mut buf),
            ) => match timed {
                Ok(r) => r,
                Err(_) => return Err(anyhow::anyhow!("FTP data stream timed out")),
            },
        };

        let n = read_res.context("FTP data stream read error")?;
        if n == 0 {
            break;
        }

        global_limiter.acquire(n).await;
        task_limiter.acquire(n).await;
        part_file.write_all_at(cursor, &buf[..n])?;
        cursor += n as u64;
        tick_bytes += n as u64;

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.2 {
            let bps = tick_bytes as f64 / dt;
            task.downloaded_bytes = cursor;
            task.speed_bps = if task.speed_bps == 0.0 {
                bps
            } else {
                task.speed_bps * 0.65 + bps * 0.35
            };
            task.eta_seconds = total_size.and_then(|tot| {
                let rem = tot.saturating_sub(cursor);
                (task.speed_bps > 1.0).then(|| (rem as f64 / task.speed_bps).ceil() as u64)
            });
            if let Some(seg) = task.segments.get_mut(0) {
                seg.downloaded = cursor;
                seg.ewma_bps = task.speed_bps;
            }
            task.updated_at = Utc::now();
            on_progress(task);
            tick_bytes = 0;
            last_tick = now;
        }
    }

    part_file.flush_all()?;
    drop(data_stream);
    let _ = send_cmd(&mut w, "QUIT").await;

    task.downloaded_bytes = cursor;
    if let Some(seg) = task.segments.get_mut(0) {
        seg.downloaded = cursor;
    }

    if *pause_rx.borrow_and_update() {
        task.status = DownloadStatus::Paused;
        task.speed_bps = 0.0;
        if let Some(seg) = task.segments.get_mut(0) {
            seg.status = SegmentStatus::Pending;
            seg.worker_id = None;
        }
        on_progress(task);
        return Ok(());
    }

    let final_dest = finalize_part_file(&part_path, &task.target_path(), task.overwrite_existing)?;
    if let Some(name) = final_dest.file_name().and_then(|s| s.to_str()) {
        task.filename = name.to_string();
    }
    if let Ok(hashes) = compute_hashes(&final_dest) {
        task.actual_sha256 = Some(hashes.sha256.clone());
        task.actual_md5 = Some(hashes.md5);
        task.actual_crc32 = Some(hashes.crc32);
        if let Some(exp) = &task.expected_sha256 {
            task.checksum_verified = Some(hashes.sha256.eq_ignore_ascii_case(exp.trim()));
        }
    }
    if let Some(seg) = task.segments.get_mut(0) {
        seg.status = SegmentStatus::Completed;
        seg.worker_id = None;
    }
    task.total_bytes = Some(cursor);
    task.status = DownloadStatus::Completed;
    task.speed_bps = 0.0;
    task.eta_seconds = Some(0);
    task.completed_at = Some(Utc::now());
    on_progress(task);
    Ok(())
}

async fn send_cmd(w: &mut tokio::net::tcp::OwnedWriteHalf, cmd: &str) -> Result<()> {
    w.write_all(format!("{}\r\n", cmd).as_bytes()).await?;
    w.flush().await?;
    Ok(())
}

async fn read_ftp_reply(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Result<(u16, String)> {
    let mut first = String::new();
    let n = reader.read_line(&mut first).await?;
    if n == 0 {
        anyhow::bail!("FTP server closed control connection");
    }
    let code: u16 = first
        .get(0..3)
        .and_then(|s| s.parse().ok())
        .context("malformed FTP status code")?;
    let mut full = first.trim().to_string();
    if first.as_bytes().get(3) == Some(&b'-') {
        let end_prefix = format!("{} ", code);
        loop {
            let mut next = String::new();
            let k = reader.read_line(&mut next).await?;
            if k == 0 {
                break;
            }
            full.push('\n');
            full.push_str(next.trim());
            if next.starts_with(&end_prefix) {
                break;
            }
        }
    }
    Ok((code, full))
}

fn parse_pasv_addr(reply: &str, fallback_host: &str) -> Result<(String, u16)> {
    let start = reply.find('(').context("PASV missing '('")?;
    let end = reply[start..].find(')').context("PASV missing ')'")? + start;
    let nums: Vec<u8> = reply[start + 1..end]
        .split(',')
        .filter_map(|p| p.trim().parse::<u8>().ok())
        .collect();
    if nums.len() != 6 {
        anyhow::bail!("invalid PASV tuple: {}", reply);
    }
    let port = ((nums[4] as u16) << 8) | (nums[5] as u16);
    let ip = if nums[0] == 0 {
        fallback_host.to_string()
    } else {
        format!("{}.{}.{}.{}", nums[0], nums[1], nums[2], nums[3])
    };
    Ok((ip, port))
}

fn parse_epsv_port(reply: &str) -> Result<u16> {
    let start = reply.find('(').context("EPSV missing '('")?;
    let end = reply[start..].find(')').context("EPSV missing ')'")? + start;
    let inner = &reply[start + 1..end];
    let delim = inner.chars().next().context("EPSV empty tuple")?;
    let port_str = inner
        .split(delim)
        .filter(|s| !s.is_empty())
        .last()
        .context("EPSV missing port")?;
    port_str.trim().parse::<u16>().context("invalid EPSV port")
}

fn is_private_or_zero_ipv4(host: &str) -> bool {
    let Ok(std::net::IpAddr::V4(v4)) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    v4.is_private() || v4.is_loopback() || v4.is_unspecified() || v4.is_link_local()
}
