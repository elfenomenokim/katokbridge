//! Saving attachments through KakaoTalk's own controls: what every platform shares, and the macOS run.
//! Windows is in win_save.rs and Android in android_save.rs.
#![cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs::{self, File, OpenOptions}, io::{Read, Write}, path::{Path, PathBuf}, thread::sleep, time::{Duration, Instant}};

#[derive(Serialize)]
pub struct Saved {
    pub(crate) path: PathBuf,
    pub(crate) original_name: String,
    pub(crate) sender: Option<String>,
    pub(crate) time: Option<String>,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
    pub(crate) already_saved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) height: Option<u32>,
}

pub(crate) fn downloads() -> Result<PathBuf> {
    Ok(std::env::home_dir().context("home directory is unavailable")?.join("Downloads"))
}

pub(crate) fn listing(dir: &Path) -> Result<BTreeSet<PathBuf>> {
    fs::read_dir(dir)?.map(|entry| entry.map(|e| e.path())).collect::<std::io::Result<_>>().context("cannot list Downloads completely")
}

pub(crate) fn filename_matches(path: &Path, name: &str) -> bool {
    let Some(candidate) = path.file_name().and_then(|v| v.to_str()) else { return false };
    if candidate == name { return true; }
    let orig = Path::new(name);
    if orig.extension().is_none() {
        let c = Path::new(candidate);
        return c.file_stem().and_then(|s| s.to_str()) == Some(name)
            && c.extension().and_then(|s| s.to_str()).is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp" | "heic"));
    }
    let Some(stem) = orig.file_stem().and_then(|x| x.to_str()) else { return false };
    let suffix = orig.extension().and_then(|x| x.to_str()).map(|s| format!(".{s}")).unwrap_or_default();
    let Some(middle) = candidate.strip_prefix(stem).and_then(|s| s.strip_suffix(&suffix)) else { return false };
    middle.strip_prefix(" (").and_then(|s| s.strip_suffix(')')).is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn free_name(name: &str, downloads: &Path, dest: &Path) -> Result<String> {
    let original = Path::new(name);
    let stem = original.file_stem().and_then(|s| s.to_str()).context("file name has no stem")?;
    let ext = original.extension().and_then(|s| s.to_str()).map(|s| format!(".{s}")).unwrap_or_default();
    for n in 1..=9999 {
        let chosen = format!("{stem} ({n}){ext}");
        if !downloads.join(&chosen).exists() && !dest.join(&chosen).exists() { return Ok(chosen); }
    }
    bail!("cannot find a free destination name")
}

/// KakaoTalk rounds its size label; compare at the precision actually displayed.
pub(crate) fn size_agrees(text: &str, bytes: u64) -> Option<bool> {
    let re = regex::Regex::new(r"(?i)(?:용량|size)\s*[:：]\s*([0-9]+(?:\.[0-9]+)?)\s*(KB|MB|GB|B)").ok()?;
    let caps = re.captures(text)?;
    let shown = caps.get(1)?.as_str();
    let (whole, frac) = shown.split_once('.').unwrap_or((shown, ""));
    let scale = 10_u128.checked_pow(u32::try_from(frac.len()).ok()?)?;
    let number = whole.parse::<u128>().ok()?.checked_mul(scale)?
        .checked_add(if frac.is_empty() { 0 } else { frac.parse().ok()? })?;
    let unit = match &caps[2].to_ascii_uppercase()[..] {
        "B" => 1_u128, "KB" => 1024, "MB" => 1024_u128.pow(2), "GB" => 1024_u128.pow(3), _ => return None,
    };
    let rounded = (u128::from(bytes).checked_mul(scale)? + unit / 2) / unit;
    Some(rounded == number)
}

/// `shown` is the row text: a download that pauses is not finished until its size agrees with the size shown there.
pub(crate) fn wait_download(dir: &Path, name: &str, before: &BTreeSet<PathBuf>, shown: &str) -> Result<PathBuf> {
    let start = Instant::now();
    let mut observed: Option<(PathBuf, u64, std::time::SystemTime, Instant)> = None;
    while start.elapsed() < Duration::from_secs(600) {
        let candidates: Vec<_> = listing(dir)?.into_iter().filter(|p| !before.contains(p) && filename_matches(p, name) && p.is_file()).collect();
        ensure!(candidates.len() <= 1, "multiple matching downloads appeared; cannot identify the saved file");
        if let Some(path) = candidates.into_iter().next() {
            let meta = fs::metadata(&path)?;
            let modified = meta.modified()?;
            match &mut observed {
                Some((old, size, time, stable)) if *old == path && *size == meta.len() && *time == modified => {
                    if stable.elapsed() >= Duration::from_secs(5) && size_agrees(shown, *size) != Some(false) { return Ok(path); }
                }
                _ => observed = Some((path, meta.len(), modified, Instant::now())),
            }
        }
        sleep(Duration::from_millis(500));
    }
    bail!("KakaoTalk did not produce a finished file named {name} within 10 minutes")
}

pub(crate) fn checksum(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 65536];
    let mut bytes = 0_u64;
    loop { let n = file.read(&mut buf)?; if n == 0 { break; } hasher.update(&buf[..n]); bytes += n as u64; }
    Ok((bytes, format!("{:x}", hasher.finalize())))
}

pub(crate) fn store(path: &Path, dest: &Path, name: &str, sender: Option<String>, time: Option<String>, already_saved: bool, photo: bool) -> Result<Saved> {
    let target = if path.parent() == Some(dest) { path.to_path_buf() } else {
        let target = dest.join(path.file_name().context("download has no filename")?);
        if already_saved && target.exists() {
            ensure!(checksum(path)? == checksum(&target)?, "destination already contains a different file: {}", target.display());
        } else {
            let mut output = OpenOptions::new().write(true).create_new(true).open(&target)
                .with_context(|| format!("destination already exists or cannot be created: {}", target.display()))?;
            let copy = (|| -> Result<()> { std::io::copy(&mut File::open(path)?, &mut output)?; output.flush()?; Ok(()) })();
            if let Err(e) = copy { let _ = fs::remove_file(&target); return Err(e); }
            if !already_saved { fs::remove_file(path)?; }
        }
        target
    };
    let (bytes, sha256) = checksum(&target)?;
    let (width, height) = if photo {
        let (w, h) = image::image_dimensions(&target).context("saved photo dimensions could not be read")?;
        (Some(w), Some(h))
    } else { (None, None) };
    Ok(Saved { path: fs::canonicalize(target)?, original_name: name.to_string(), sender, time, bytes, sha256, already_saved, width, height })
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::{Window, history::{Row, Sender}, native::RoomRows};

    pub fn run(window: &Window, filter: Option<&str>, photo: bool, last: usize, dest: Option<&Path>) -> Result<Vec<Saved>> {
        ensure!(filter.is_none_or(|s| !s.is_empty()), "file name filter must not be empty");
        let downloads = downloads()?;
        let dest = dest.unwrap_or(&downloads);
        fs::create_dir_all(dest).context("cannot create destination directory")?;
        let dest = fs::canonicalize(dest)?;
        let downloads = fs::canonicalize(downloads).context("Downloads directory is unavailable")?;
        let mut rows = RoomRows::new(window).context("KakaoTalk did not expose this room's message rows")?;
        ensure!(rows.begin(), "cannot reach the newest messages");
        let mut seen = Vec::new();
        while let Some(placed) = rows.next() { seen.push(placed); }
        // Resolve continuation senders from the older rows, not from a guessed name.
        let mut sender = None;
        let mut names = Vec::with_capacity(seen.len());
        for placed in seen.iter().rev() {
            if let Row::Message { from, .. } = &placed.row {
                match from { Sender::Name(s) => sender = Some(s.clone()), Sender::Me => sender = Some("me".into()), Sender::Unknown => sender = None, Sender::Above => {} }
            }
            names.push(sender.clone());
        }
        names.reverse();
        let mut matches = Vec::new();
        for (placed, sender) in seen.iter().zip(names) {
            if let Row::Message { from, time, texts } = &placed.row {
                if matches!(from, Sender::Me) || sender.as_deref() == Some("me") { continue; }
                // One bubble can hold several photos: it is one match, and every photo in it is saved.
                if filter.is_none() && texts.iter().any(|t| t == "[사진]") {
                    matches.push((placed, sender.clone(), time.clone(), None));
                }
                for text in texts {
                    if photo || text == "[사진]" { continue; }
                    let name = text.strip_prefix("[파일] ").or_else(|| text.split_once(" 유효기간:").map(|(name, _)| name));
                    let Some(name) = name else { continue };
                    if filter.is_some_and(|f| !name.contains(f)) { continue; }
                    ensure!(Path::new(name).file_name().and_then(|s| s.to_str()) == Some(name), "unsafe filename in message");
                    matches.push((placed, sender.clone(), time.clone(), Some(name.to_string())));
                }
            }
        }
        ensure!(matches.len() >= last, "only {} matching received files are loaded; older files may be too far up or expired", matches.len());
        let mut saved = Vec::new();
        for (placed, sender, time, name) in matches.into_iter().take(last) {
            let Some(name) = name else {
                let count = if let Row::Message { texts, .. } = &placed.row { texts.iter().filter(|t| *t == "[사진]").count() } else { 0 };
                for ordinal in 0..count {
                    let one = (|| {
                        let before = listing(&downloads)?;
                        let proposed = rows.save_photo_at(placed.index, ordinal, count, &downloads)?;
                        let downloaded = wait_download(&downloads, &proposed, &before, "")?;
                        let original = downloaded.file_name().and_then(|s| s.to_str()).context("photo filename is unavailable")?.to_string();
                        store(&downloaded, &dest, &original, sender.clone(), time.clone(), false, true)
                    })();
                    saved.push(if ordinal > 0 { one.with_context(|| format!("saved {ordinal} of {count} photos from this bundle"))? } else { one? });
                }
                continue;
            };
            let (buttons, details) = rows.attachment_controls(placed.index, &name)?;
            let row_text = if let Row::Message { texts, .. } = &placed.row { texts.join(" ") } else { String::new() };
            let evidence = format!("{} {row_text}", details.join(" "));
            let already = buttons.iter().any(|s| matches!(s.as_str(), "열기" | "Open" | "Finder에서 보기" | "Show in Finder"));
            let save_button = buttons.iter().any(|s| matches!(s.as_str(), "저장" | "Save"));
            let existing = downloads.join(&name);
            if already && !save_button {
                let button = buttons.iter().find(|s| matches!(s.as_str(), "열기" | "Open" | "Finder에서 보기" | "Show in Finder")).unwrap();
                let meta = fs::metadata(&existing).with_context(|| format!("KakaoTalk shows {button}, but {name} is not in Downloads"))?;
                ensure!(meta.is_file(), "KakaoTalk shows {button}, but {name} in Downloads is not a regular file");
                match size_agrees(&evidence, meta.len()) {
                    Some(true) => {},
                    Some(false) => bail!("KakaoTalk shows {button}, but {name} in Downloads has a different size from the row"),
                    None => bail!("KakaoTalk shows {button}, but its file size could not be read"),
                }
                saved.push(store(&existing, &dest, &name, sender, time, true, false)?);
                continue;
            }
            let before = listing(&downloads)?;
            let target_name = if existing.exists() || dest.join(&name).exists() {
                let chosen = free_name(&name, &downloads, &dest)?;
                rows.save_file_as(placed.index, &name, &chosen, &downloads)?;
                chosen
            } else {
                rows.press_save(placed.index, &name)?;
                name.clone()
            };
            let downloaded = wait_download(&downloads, &target_name, &before, &evidence)?;
            saved.push(store(&downloaded, &dest, &name, sender, time, false, false)?);
        }
        rows.finish()?;
        Ok(saved)
    }
}
#[cfg(target_os = "macos")]
pub use mac::run;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_matches_displayed_rounding() {
        assert_eq!(size_agrees("용량: 100.5MB", 105_350_237), Some(true));
        assert_eq!(size_agrees("용량: 100.5MB", 10), Some(false));
        assert_eq!(size_agrees("no size", 10), None);
    }

    #[test]
    fn only_the_original_or_numbered_download_name_matches() {
        assert!(filename_matches(Path::new("/tmp/report.xlsx"), "report.xlsx"));
        assert!(filename_matches(Path::new("/tmp/report (2).xlsx"), "report.xlsx"));
        assert!(!filename_matches(Path::new("/tmp/report-old.xlsx"), "report.xlsx"));
        assert!(!filename_matches(Path::new("/tmp/other.xlsx"), "report.xlsx"));
        assert!(!filename_matches(Path::new("/tmp/report ().xlsx"), "report.xlsx"));
    }
}
