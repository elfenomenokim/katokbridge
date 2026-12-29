//! Save a received attachment from the exact Windows conversation.
use crate::{
    Window,
    history::{Row, Sender},
    native::{self, SaveRoom},
    ocr::Line,
    save::{self, Saved},
    win_history,
};
use anyhow::{Context, Result, bail, ensure};
use image::RgbImage;
use std::{
    fs,
    path::{Path, PathBuf},
    thread::sleep,
    time::Duration,
};

// A name from a message or a save dialog must be a literal leaf, not a path,
// NTFS stream, DOS device, wildcard or environment-variable expansion.
fn safe_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', '<', '>', ':', '"', '|', '*', '?', '%'])
        && !name.chars().any(char::is_control)
        && !matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        && !base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Bubble {
    left: u32,
    right: u32,
    top: u32,
    bottom: u32,
}

impl Bubble {
    fn crop(self, image: &RgbImage) -> RgbImage {
        image::imageops::crop_imm(image, self.left, self.top, self.right - self.left, self.bottom - self.top)
            .to_image()
    }

    fn received(self, width: u32) -> bool {
        self.left < width / 4 && self.left < width - self.right
    }
}

/// The UIA list exposes just its scrollbar. Ctrl+A paints a translucent,
/// round-cornered selection per message; the straight sides separate even
/// adjacent photos with the same sender, minute and width.
fn bubbles(plain: &RgbImage, selected: &RgbImage) -> Vec<Bubble> {
    let mut rows = Vec::<Bubble>::new();
    for y in 0..plain.height() {
        let changed = |x: &u32| {
            let a = plain.get_pixel(*x, y);
            let b = selected.get_pixel(*x, y);
            a.0.into_iter().zip(b.0).any(|(a, b)| a.abs_diff(b) > 12)
        };
        let mut line = (0..plain.width()).filter(changed);
        let (Some(left), Some(right)) = (line.next(), line.next_back()) else { continue };
        let right = right + 1;
        if right - left < 14 {
            continue;
        }
        if let Some(last) = rows.last_mut()
            && last.bottom == y
            && (last.left, last.right) == (left, right)
        {
            last.bottom += 1;
        } else {
            rows.push(Bubble { left, right, top: y, bottom: y + 1 });
        }
    }
    rows.retain(|r| r.bottom - r.top >= 12);
    rows.reverse();
    rows
}

// The scroll step is not assumed: match the overlapping message pixels,
// excluding the fixed header and scrollbar. A repeated strip is not a match.
fn displacement(before: &RgbImage, after: &RgbImage) -> Result<u32> {
    let (w, h) = before.dimensions();
    ensure!(
        w > 120 && h > 180 && after.dimensions() == (w, h),
        "the message list is too small or changed size"
    );
    let same = |y, dy| (20..w - 30).all(|x| before.get_pixel(x, y) == after.get_pixel(x, y + dy));
    let mut shifts = (0..h / 2).filter(|dy| (48..h / 2).step_by(4).all(|y| same(y, *dy)));
    let shift = shifts.next().context("could not match the overlapping conversation rows")?;
    ensure!(shifts.next().is_none(), "more than one conversation row matches after scrolling");
    Ok(shift)
}

enum Action {
    Save,
    Existing,
    Viewer,
}

fn control(lines: &[Line], photo: bool) -> Result<(Action, &Line)> {
    let mut lines = lines.iter().filter(|l| !l.text.trim().is_empty());
    let first = lines.next().context("KakaoTalk did not expose the attachment menu labels")?;
    let second = lines.next().context("KakaoTalk did not expose the second attachment menu label")?;
    let clean = |s: &str| s.split_whitespace().collect::<String>();
    match (photo, clean(&first.text).as_str(), clean(&second.text).as_str()) {
        (true, "저장" | "Save", "답장" | "Reply") => Ok((Action::Save, first)),
        (true, "폴더열기" | "콜더열기" | "OpenFolder", "답장" | "Reply") => {
            Ok((Action::Viewer, first))
        }
        (false, "저장" | "Save", "다른이름으로저장" | "SaveAs") => Ok((Action::Save, second)),
        // WinOCR reads the first glyph of 폴더 as 콜 in this two-command menu.
        (false, "열기" | "Open", "폴더열기" | "콜더열기" | "OpenFolder") => {
            Ok((Action::Existing, second))
        }
        _ => bail!("the attachment menu has no verified Save As, Open Folder or photo Save command"),
    }
}

fn size_label(row: &RgbImage) -> Result<(String, String)> {
    let size = regex::Regex::new(r"(?i)^(?:용량|size)[:：]?([0-9]+(?:\.[0-9]+)?)(bytes?|KB|MB|GB|B)$")?;
    // At 100% the size line is only ten pixels tall. WinOCR can lose the
    // decimal point at this size; enlarge the entire row, never infer a digit.
    for factor in 1..=2 {
        let enlarged;
        let input = if factor == 1 {
            row
        } else {
            enlarged = image::imageops::resize(
                row,
                row.width() * factor,
                row.height() * factor,
                image::imageops::FilterType::CatmullRom,
            );
            &enlarged
        };
        let lines = native::ocr(input)?;
        for line in lines {
            let text = line.text.split_whitespace().collect::<String>();
            if let Some(caps) = size.captures(&text) {
                return Ok((caps[1].to_owned(), caps[2].to_ascii_uppercase()));
            }
        }
    }
    bail!("the file size is not readable in the attachment row")
}

fn existing(dir: &Path, name: &str, row: &RgbImage) -> Result<PathBuf> {
    let (value, unit) = size_label(row)?;
    let mut matches = Vec::new();
    for path in save::listing(dir)? {
        if save::filename_matches(&path, name)
            && path.symlink_metadata()?.is_file()
            && size_matches(&value, &unit, path.metadata()?.len())
        {
            matches.push(path);
        }
    }
    ensure!(
        matches.len() == 1,
        "Open Folder did not identify exactly one matching file by name and displayed size"
    );
    Ok(matches.remove(0))
}

// Windows truncates the displayed fractional kilobytes (6122 bytes = 5.97 KB).
fn size_matches(value: &str, unit: &str, len: u64) -> bool {
    let divisor = match unit {
        "B" | "BYTE" | "BYTES" => 1,
        "KB" => 1024,
        "MB" => 1024_u128.pow(2),
        "GB" => 1024_u128.pow(3),
        _ => return false,
    };
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let Ok(places) = u32::try_from(fraction.len()) else { return false };
    if places > 3 {
        return false;
    }
    let scaled = u128::from(len) * 10u128.pow(places) / divisor;
    format!("{whole}{fraction}").parse::<u128>().ok() == Some(scaled)
}

fn target_folder(dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir).context("cannot create the destination directory")?;
    let dir = std::path::absolute(dir)?;
    ensure!(
        dir.is_dir() && !dir.to_string_lossy().contains('%'),
        "the destination is not a literal directory"
    );
    Ok(dir)
}

struct Attachment<'a> {
    name: Option<&'a str>,
    sender: &'a str,
    time: Option<String>,
}

impl Attachment<'_> {
    fn save(&self, room: &SaveRoom, row: Bubble, plain: &RgbImage, dest: Option<&Path>) -> Result<Saved> {
        let photo = self.name.is_none();
        let image = row.crop(plain);
        ensure!(
            row.right - row.left > 75 && row.bottom - row.top > 62,
            "the copied attachment has no full-size bubble"
        );
        ensure!(row.crop(&room.frame()?) == image, "the attachment row changed before saving");
        let (cx, cy) = (row.left.midpoint(row.right), row.top.midpoint(row.bottom));
        let menu = room.menu(cx, cy)?;
        let panel = menu.image()?;
        let lines = native::ocr(&panel)?;
        let (action, line) = control(&lines, photo)?;
        let [left, top, w, h] = line.rect;
        let pixel = |fraction: f32, extent: u32| -> Result<u32> {
            ensure!((0.0..1.0).contains(&fraction), "the attachment action lies outside its menu");
            // A bounded normalized OCR coordinate, rounded to its containing pixel.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Ok((f64::from(fraction) * f64::from(extent)).round() as u32)
        };
        let x = pixel(left + w / 2., panel.width())?;
        let y = pixel(top + h / 2., panel.height())?;
        ensure!(panel == menu.image()?, "the attachment menu changed before saving");
        let (path, name, already) = match action {
            Action::Existing => {
                let name = self.name.context("no file name is available")?;
                let folder = menu.folder(x, y)?;
                (existing(&folder, name, &image)?, name.to_string(), true)
            }
            Action::Save | Action::Viewer => {
                let picker = if matches!(action, Action::Viewer) {
                    drop(menu);
                    ensure!(row.crop(&room.frame()?) == image, "the photo changed before opening the viewer");
                    room.photo(cx, cy, self.sender)?
                } else {
                    menu.save(x, y)?
                };
                let name = picker.name.clone();
                ensure!(safe_name(&name), "the proposed file name is not a safe Windows file name");
                if let Some(expected) = self.name {
                    ensure!(
                        expected == name,
                        "the file name in Save As does not match the copied attachment"
                    );
                } else {
                    ensure!(
                        matches!(
                            Path::new(&name)
                                .extension()
                                .and_then(|s| s.to_str())
                                .map(str::to_ascii_lowercase)
                                .as_deref(),
                            Some("jpg" | "jpeg" | "png")
                        ),
                        "the photo dialog did not propose a supported image"
                    );
                }
                let dir = match dest {
                    Some(d) => d.to_owned(),
                    None => picker.folder()?,
                };
                let before = save::listing(&dir)?;
                let chosen = if dir.join(&name).try_exists()? {
                    save::free_name(&name, &dir, &dir)?
                } else {
                    name.clone()
                };
                picker.accept(&dir.join(&chosen))?;
                let path = save::wait_download(&dir, &chosen, &before, "")?;
                ensure!(
                    path == dir.join(&chosen) && path.symlink_metadata()?.is_file(),
                    "the completed download does not match Save As"
                );
                (path, name, false)
            }
        };
        let dir = dest.or_else(|| path.parent()).context("the saved file has no folder")?;
        // Windows may still have the finished-looking file open for writing.
        use std::os::windows::fs::OpenOptionsExt;
        let _read = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .context("the download is still being written or cannot be opened")?;
        let mut saved =
            save::store(&path, dir, &name, Some(self.sender.to_owned()), self.time.clone(), already, photo)?;
        // Keep the ordinary absolute Windows path usable in Explorer, not
        // the verbatim namespace prefix added by fs::canonicalize.
        saved.path = dir.join(path.file_name().context("the download has no file name")?);
        Ok(saved)
    }
}

// A bundle is one copied row, not several individually addressable photos.
// Do not silently skip it and return an older single picture instead.
fn photo_count(text: &str) -> Option<usize> {
    if text == "[사진]" {
        return Some(1);
    }
    text.strip_prefix("사진 ")?.strip_suffix('장')?.parse().ok()
}

pub fn run(
    window: &Window,
    filter: Option<&str>,
    photo: bool,
    last: usize,
    dest: Option<&Path>,
) -> Result<Vec<Saved>> {
    ensure!(filter.is_none_or(|f| !f.is_empty()), "file name filter must not be empty");
    native::guard(0)?;
    let dest = dest.map(target_folder).transpose()?;
    let shown = native::Shown::new(window);
    let w = shown.as_ref().map_or(window, |(_, w)| w);
    native::wait_drawn(w);
    let mut room = SaveRoom::new(w)?;
    let (copy, mut marked, mut plain) = room.page()?;
    let own = crate::index::Index::own_name(&crate::data_path()?);
    let rows = win_history::parse(&copy, own.as_deref())
        .context("KakaoTalk did not copy recognizable sender and time rows")?;
    let mut messages = rows.iter().rev().filter_map(|(r, _)| match r {
        Row::Message { from, time, texts } => Some((from, time, texts.first()?)),
        _ => None,
    });
    let matches = |text: &str| {
        (photo_count(text).is_some() && filter.is_none())
            || (!photo
                && text.strip_prefix("[파일] ").is_some_and(|name| filter.is_none_or(|f| name.contains(f))))
    };
    let available =
        messages.clone().filter(|(from, _, text)| matches!(from, Sender::Name(_)) && matches(text)).count();
    ensure!(available >= last, "only {available} matching attachments are loaded");
    let mut saved = Vec::new();
    // Start at the end of the conversation. A wheel step moves the previous
    // top edge down by the measured overlap; process only newly exposed rows.
    let mut boundary = plain.height();
    for _ in 0..32 {
        let rects = bubbles(&plain, &marked);
        ensure!(!rects.is_empty(), "KakaoTalk did not expose the selected message rectangles");
        for r in rects {
            if r.top + 4 >= boundary || r.top < 36 {
                continue;
            }
            let Some((from, time, text)) = messages.next() else { break };
            boundary = r.top;
            let Sender::Name(sender) = from else {
                continue;
            };
            if !r.received(plain.width()) || !matches(text) {
                continue;
            }
            if let Some(count) = photo_count(text).filter(|n| *n != 1) {
                bail!("KakaoTalk grouped {count} photos into one row without individual save controls");
            }
            let name = text.strip_prefix("[파일] ");
            ensure!(name.is_none_or(safe_name), "unsafe Windows file name in the copied attachment");
            let item = Attachment { name, sender, time: time.clone() };
            saved.push(item.save(&room, r, &plain, dest.as_deref())?);
            if saved.len() == last {
                return Ok(saved);
            }
            sleep(Duration::from_millis(150));
        }
        if !messages.clone().any(|(from, _, text)| matches!(from, Sender::Name(_)) && matches(text)) {
            break;
        }
        let before = room.frame()?;
        room.older()?;
        let (now, selected, after) = room.page()?;
        ensure!(now.ends_with(&copy), "the conversation changed while looking for attachments");
        let dy = displacement(&before, &after)?;
        if dy == 0 {
            break;
        }
        boundary = boundary.saturating_add(dy);
        (marked, plain) = (selected, after);
    }
    bail!("only {} matching received attachments were found in the loaded rows", saved.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn save_names_are_literal_windows_leaves() {
        for good in ["보고서 (1).xlsx", "read me.txt", "camera.photo.jpg"] {
            assert!(safe_name(good));
        }
        for bad in [
            "", "..", r"..\x", "a/x", r"C:one", "a:b.txt", "two.", "x ", "NUL.txt", "cOm2.pdf", "LPT¹",
            "%temp%", "x*\n",
        ] {
            assert!(!safe_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn distinguish_single_photos_from_grouped_rows_and_text() {
        assert_eq!(photo_count("[사진]"), Some(1));
        assert_eq!(photo_count("사진 3장"), Some(3));
        assert_eq!(photo_count("사진 3장 보냅니다"), None);
    }

    #[test]
    fn windows_size_truncates_kilobytes_and_refuses_wrong_bytes() {
        assert!(size_matches("5.97", "KB", 6122));
        assert!(!size_matches("5.98", "KB", 6122));
        assert!(size_matches("39", "BYTES", 39));
        assert!(!size_matches("39", "BYTES", 18));
    }

    #[test]
    fn two_adjacent_received_bubbles_and_an_outgoing_one() {
        let plain = RgbImage::from_pixel(300, 240, Rgb([230, 230, 230]));
        let mut marked = plain.clone();
        for (x, y) in [(25, 40), (25, 100), (173, 160)] {
            for dy in 0..60 {
                let inset = u32::from(dy == 0 || dy == 59);
                for dx in inset..100 - inset {
                    marked.put_pixel(x + dx, y + dy, Rgb([150, 150, 150]));
                }
            }
        }
        let rows = bubbles(&plain, &marked);
        assert_eq!(rows.len(), 3);
        assert!(!rows[0].received(300));
        assert!(rows[1].received(300) && rows[2].received(300));
        assert!(rows[1].top > rows[2].bottom);
    }

    #[test]
    fn scroll_needs_a_unique_overlap() {
        let before = RgbImage::from_fn(300, 240, |_, y| Rgb([u8::try_from(y).unwrap(); 3]));
        let mut after = RgbImage::new(300, 240);
        image::imageops::overlay(&mut after, &before, 0, 85);
        assert_eq!(displacement(&before, &after).unwrap(), 85);
        assert_eq!(displacement(&after, &after).unwrap(), 0);
        let blank = RgbImage::new(300, 240);
        assert!(displacement(&blank, &blank).is_err());
    }

    #[test]
    fn never_press_open_or_use_the_file_save_for_a_photo() {
        let lines = |a: &str, b: &str| [a, b].map(|s| Line { text: s.into(), rect: [0.; 4], score: None });
        let already = lines("열기", "폴더 열기");
        let new = lines("저장", "다른 이름으로 저장");
        let photo = lines("저장", "답장");
        assert!(matches!(control(&already,false),Ok((Action::Existing,l)) if l.text=="폴더 열기"));
        assert!(matches!(control(&new,false),Ok((Action::Save,l)) if l.text=="다른 이름으로 저장"));
        assert!(control(&new, true).is_err());
        assert!(control(&photo, false).is_err());
        assert!(control(&photo, true).is_ok());
        assert!(matches!(control(&lines("콜더 열기", "답장"), true), Ok((Action::Viewer, _))));
        assert!(control(&lines("열기", "답장"), true).is_err());
        assert!(control(&lines("열기", "삭제"), false).is_err());
    }
}
