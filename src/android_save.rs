//! Save through `KakaoTalk`'s viewer, not its private cache. `MediaStore` gives the
//! completed export an ID, even when two received files have the same name.
use crate::{
    android::{Device, Node},
    normal,
    save::{self, Saved},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    path::Path,
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

type Rect = [i32; 4];

fn find<'a>(nodes: &'a [Node], id: &str) -> Option<&'a Node> {
    nodes.iter().find(|n| n.id == id)
}

fn text(nodes: &[Node], id: &str) -> Option<String> {
    find(nodes, id).map(|n| normal(&n.text)).filter(|s| !s.is_empty())
}

fn tap(d: &Device, [x, y, right, bottom]: Rect) -> Result<()> {
    d.tap(x.midpoint(right), y.midpoint(bottom))
}

#[derive(Debug, PartialEq)]
enum Kind {
    File {
        name: String,
        size: String,
        cached: bool,
    },
    Photos(usize),
}

#[derive(Debug, PartialEq)]
struct Bubble {
    rect: Rect,
    target: Rect,
    sender: Option<String>,
    kind: Option<Kind>,
}

fn bubble(row: &[Node]) -> Option<Bubble> {
    let rect = row[0].rect;
    let body = find(row, "bubble")?;
    let mut item = Bubble {
        rect,
        target: body.rect,
        sender: text(row, "nickname"),
        kind: None,
    };
    // A continuation still has the profile column but no nickname. The sender's
    // own bubbles have no such column, and sit against the opposite edge.
    if find(row, "profile_layout").is_none_or(|p| p.rect[2] > body.rect[0]) {
        return Some(item);
    }
    if find(row, "progress_container").is_some() && find(row, "txt_size").is_some() {
        if let (Some(name), Some(size)) = (text(row, "message"), text(row, "txt_size")) {
            item.kind = Some(Kind::File {
                name,
                size,
                cached: find(row, "thumbnail").is_some(),
            });
        }
    } else if find(row, "media_container").is_some() {
        if find(row, "rcv").is_some() {
            let mut tiles = row.iter().filter(|n| n.id == "thumbnail");
            if let Some(first) = tiles.next() {
                item.target = first.rect;
                item.kind = Some(Kind::Photos(1 + tiles.count()));
            }
        } else if matches!(text(row, "image").as_deref(), Some("사진" | "Photo")) {
            item.kind = Some(Kind::Photos(1));
        }
    }
    Some(item)
}

#[derive(PartialEq)]
struct Page {
    view: Rect,
    rows: Vec<Bubble>,
}

fn page(nodes: &[Node], chat: &str) -> Result<Page> {
    ensure!(
        text(nodes, "toolbar_default_title_text").as_deref() == Some(chat),
        "the exact room title is missing from KakaoTalk's Android toolbar"
    );
    let mut view = find(nodes, "chat_log_recycler_list")
        .context("KakaoTalk's Android message list is missing")?
        .rect;
    if let Some(input) = find(nodes, "input_window_layout") {
        view[3] = view[3].min(input.rect[1]);
    }
    let mut rows = Vec::new();
    let mut sender = None;
    for (i, root) in nodes.iter().enumerate().filter(|(_, n)| n.id == "bubble_root") {
        let end = nodes[i + 1..]
            .iter()
            .position(|n| n.id == "bubble_root" || n.id == "input_window_layout")
            .map_or(nodes.len(), |n| i + 1 + n);
        if root.rect[0] >= view[0]
            && root.rect[2] <= view[2]
            && let Some(mut row) = bubble(&nodes[i..end])
        {
            if row.sender.is_some() || find(&nodes[i..end], "profile_layout").is_none() {
                sender.clone_from(&row.sender);
            }
            row.sender.clone_from(&sender);
            rows.push(row);
        }
    }
    Ok(Page { view, rows })
}

// The first row may be clipped above its nickname or file name. Defer it
// until the next swipe. Locate the overlap by row geometry, not file names:
// adjacent messages can be indistinguishable, including identical photos.
fn overlap(old: &Page, new: &Page, step: i32) -> Result<usize> {
    ensure!(
        old.view == new.view,
        "the Android conversation changed size while scrolling"
    );
    let first = old
        .rows
        .first()
        .context("there are no visible KakaoTalk bubbles to scroll from")?;
    let (index, delta) = new
        .rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let dy = row.rect[3] - first.rect[3];
            (row.target[0] == first.target[0] && dy > 0 && row.rect[3] < new.view[3]).then_some((i, dy))
        })
        .min_by_key(|(_, dy)| (dy - step).abs())
        .context("KakaoTalk's overlapping message row was not found after scrolling")?;
    ensure!(
        (delta - step).abs() < step / 2,
        "KakaoTalk scrolled too far to identify the next attachment"
    );
    Ok(index + usize::from(first.rect[1] <= old.view[1]))
}

fn safe_name(name: &str) -> bool {
    !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && Path::new(name).file_name().and_then(|s| s.to_str()) == Some(name)
}

fn size_matches(label: &str, bytes: u64) -> bool {
    let amount = label
        .trim_start_matches("용량")
        .trim_start_matches("Size")
        .trim_start_matches([' ', ':']);
    save::size_agrees(&format!("Size: {amount}"), bytes) == Some(true)
}

const MEDIA: &str = "content://media/external/file";

#[derive(Debug, PartialEq)]
struct Export {
    id: u64,
    bytes: u64,
    name: String,
}

fn selection(photo: bool) -> String {
    let dir = if photo { "Pictures" } else { "Download" };
    format!("owner_package_name='com.kakao.talk' AND relative_path='{dir}/KakaoTalk/'")
}

fn exports(raw: &str) -> Result<BTreeMap<u64, Export>> {
    let mut files = BTreeMap::new();
    if raw.trim() == "No result found." {
        return Ok(files);
    }
    let invalid = "Android did not return a complete KakaoTalk MediaStore listing";
    ensure!(!raw.trim().is_empty(), invalid);
    for line in raw.lines() {
        let (_, fields) = line
            .strip_prefix("Row: ")
            .and_then(|s| s.split_once(" _id="))
            .context(invalid)?;
        let (id, fields) = fields.split_once(", _size=").context(invalid)?;
        let (size, fields) = fields.split_once(", is_pending=").context(invalid)?;
        let (pending, name) = fields.split_once(", _display_name=").context(invalid)?;
        let id = id.parse().context(invalid)?;
        let bytes = if pending == "0" && size != "NULL" {
            size.parse().context(invalid)?
        } else {
            0
        };
        ensure!(
            files
                .insert(
                    id,
                    Export {
                        id,
                        bytes,
                        name: name.into()
                    }
                )
                .is_none(),
            invalid
        );
    }
    Ok(files)
}

fn listing(d: &Device, photo: bool) -> Result<BTreeMap<u64, Export>> {
    exports(&d.shell(&format!(
        "content query --uri {MEDIA} --projection _id:_size:is_pending:_display_name --where \"{}\"",
        selection(photo)
    ))?)
}

fn exported_name(actual: &str, original: &str) -> bool {
    if save::filename_matches(Path::new(actual), original) {
        return true;
    }
    let Some(len) = Path::new(original)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::len)
    else {
        return false;
    };
    actual
        .strip_prefix(&original[..len])
        .and_then(|n| n.strip_suffix(&original[len..]))
        .and_then(|s| s.strip_prefix('-'))
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
}

fn wait_exports(d: &Device, before: &BTreeMap<u64, Export>, kind: &Kind) -> Result<Vec<Export>> {
    let photo = matches!(kind, Kind::Photos(_));
    let count = match kind {
        Kind::Photos(n) => *n,
        Kind::File { .. } => 1,
    };
    let start = Instant::now();
    loop {
        let new: Vec<_> = listing(d, photo)?
            .into_values()
            .filter(|e| !before.contains_key(&e.id))
            .collect();
        ensure!(
            new.len() <= count,
            "other KakaoTalk downloads appeared; no device file was removed"
        );
        if new.len() == count && new.iter().all(|e| e.bytes > 0) {
            ensure!(
                new.iter().all(|e| safe_name(&e.name)),
                "KakaoTalk returned an unsafe download name"
            );
            if let Kind::File { name, size, .. } = kind {
                ensure!(
                    exported_name(&new[0].name, name) && size_matches(size, new[0].bytes),
                    "the downloaded file does not match the name and size in the message"
                );
            }
            return Ok(new);
        }
        ensure!(
            start.elapsed() < Duration::from_secs(60),
            "KakaoTalk did not publish the expected completed download in Android MediaStore"
        );
        sleep(Duration::from_millis(400));
    }
}

fn copy_export(
    d: &Device,
    file: &Export,
    dest: &Path,
    kind: &Kind,
    sender: Option<String>,
    time: Option<String>,
) -> Result<Saved> {
    let (original, cached, photo) = match kind {
        Kind::File { name, cached, .. } => (name, *cached, false),
        Kind::Photos(_) => (&file.name, false, true),
    };
    let uri = format!("{MEDIA}/{}", file.id);
    let mut path = dest.join(original);
    if path.try_exists()? {
        path = dest.join(save::free_name(original, dest, dest)?);
    }
    // Never let adb open a user path itself: it would truncate an existing file.
    let output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .context("cannot create a new attachment file")?;
    let result = (|| -> Result<Saved> {
        let mut child = Command::new("adb")
            .args(["-s", d.serial(), "exec-out", "content", "read", "--uri", &uri])
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(Stdio::null())
            .spawn()
            .context("adb could not read the saved attachment")?;
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "adb could not copy the saved attachment");
                break;
            }
            if started.elapsed() > Duration::from_secs(600) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("adb did not finish copying the attachment within ten minutes");
            }
            sleep(Duration::from_millis(50));
        }
        let saved = save::store(&path, dest, original, sender, time, cached, photo)?;
        let hash = d.shell(&format!("content read --uri {uri} | sha256sum"))?;
        ensure!(
            file.bytes == saved.bytes && hash.split_whitespace().next() == Some(&saved.sha256),
            "attachment size or SHA-256 differs from Android; the device copy was kept"
        );
        Ok(saved)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&path);
    }
    let saved = result?;
    // Never delete a pre-existing row, a private cache file, or a path derived
    // from the chat. Restrict cleanup to the verified MediaStore ID and owner.
    let where_clause = selection(photo);
    d.shell(&format!(
        "content delete --uri {uri} --where \"{where_clause} AND is_pending=0 AND _size={}\"",
        file.bytes
    ))?;
    ensure!(
        !listing(d, photo)?.contains_key(&file.id),
        "the attachment was saved but Android kept the new device copy"
    );
    Ok(saved)
}

fn viewer(d: &Device, chat: &str, row: &Bubble, kind: &Kind) -> Result<Vec<Node>> {
    tap(d, row.target)?;
    let mut nodes = d.nodes()?;
    // First tap on an uncached file downloads it into KakaoTalk. Reopen only
    // the same bubble after its download arrow has become a file thumbnail.
    if let Kind::File {
        name,
        size,
        cached: false,
    } = kind
    {
        let start = Instant::now();
        while find(&nodes, "chat_log_recycler_list").is_some() {
            let current = page(&nodes, chat)?;
            let same = current
                .rows
                .iter()
                .find(|b| b.rect == row.rect)
                .context("the downloading file bubble moved")?;
            let Some(Kind::File {
                name: seen,
                size: shown,
                cached,
            }) = &same.kind
            else {
                bail!("the downloading file bubble disappeared")
            };
            ensure!(
                name == seen && size == shown,
                "the downloading file bubble changed"
            );
            if *cached {
                tap(d, same.target)?;
                nodes = d.nodes()?;
                break;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(600),
                "KakaoTalk did not finish downloading the file"
            );
            nodes = d.nodes()?;
        }
    }
    Ok(nodes)
}

fn export(d: &Device, nodes: &[Node], kind: &Kind) -> Result<Vec<Export>> {
    ensure!(
        find(nodes, "media_view_layout").is_some(),
        "KakaoTalk did not open its attachment viewer"
    );
    let photo = matches!(kind, Kind::Photos(_));
    // Large originals first show an empty photo_frame with a tap-to-view
    // overlay. Load it in the same viewer before pressing Save.
    let mut loaded;
    let nodes = if photo
        && text(nodes, "photo_frame").is_none()
        && let Some(action) =
            find(nodes, "btn_action").filter(|n| matches!(n.text.as_str(), "사진" | "Photo"))
        && matches!(
            text(nodes, "progress_download_guide").as_deref(),
            Some("눌러서 보기" | "Tap to view")
        ) {
        tap(d, action.rect)?;
        let start = Instant::now();
        loop {
            loaded = d.nodes()?;
            ensure!(
                find(&loaded, "media_view_layout").is_some(),
                "KakaoTalk left the photo viewer while loading the original"
            );
            if text(&loaded, "photo_frame").is_some() {
                break;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(60),
                "KakaoTalk did not load the original photo"
            );
        }
        if find(&loaded, "bottom_area").is_none()
            && let Some(frame) = find(&loaded, "photo_frame")
        {
            tap(d, frame.rect)?;
            loaded = d.nodes()?;
        }
        &loaded[..]
    } else {
        nodes
    };
    let frame = text(nodes, "photo_frame").context("the Android viewer has no attachment description")?;
    match kind {
        Kind::File { name, .. } => ensure!(
            frame == *name && text(nodes, "icon_thumbnail_file_name").as_ref() == Some(name),
            "the Android viewer shows a different file"
        ),
        Kind::Photos(_) => ensure!(
            frame.ends_with("사진") || frame.to_lowercase().ends_with("photo"),
            "the Android viewer did not identify a photo"
        ),
    }
    let save = find(nodes, "btn_save")
        .filter(|n| matches!(n.text.as_str(), "저장" | "Save"))
        .context("the Android viewer has no Save button")?;
    let before = listing(d, photo)?;
    tap(d, save.rect)?;
    if matches!(kind, Kind::Photos(n) if *n > 1) {
        let menu = d.nodes()?;
        let all = menu
            .iter()
            .find(|n| {
                n.id == "txt_title" && matches!(n.text.as_str(), "묶음사진 전체 저장" | "Save All Photos")
            })
            .context("KakaoTalk did not offer Save All Photos for this bundle")?;
        tap(d, all.rect)?;
    }
    wait_exports(d, &before, kind)
}

fn save_row(
    d: &Device,
    chat: &str,
    row: &Bubble,
    kind: &Kind,
    dest: &Path,
    saved: &mut Vec<Saved>,
) -> Result<Page> {
    let nodes = match viewer(d, chat, row, kind) {
        Ok(nodes) => nodes,
        Err(e) => {
            // Android can launch a system chooser instead of KakaoTalk's viewer.
            if d.shell("dumpsys activity activities | grep -m1 ResumedActivity")
                .is_ok_and(|s| s.contains("ResolverActivity") || s.contains("ChooserActivity"))
            {
                d.shell("input keyevent 4")?;
                page(&d.nodes()?, chat)?;
                bail!("Android opened an app chooser instead of KakaoTalk's attachment viewer");
            }
            return Err(e);
        }
    };
    let sender = text(&nodes, "toolbar_default_title_text").or_else(|| row.sender.clone());
    let time = text(&nodes, "toolbar_sub_title_text").map(|t| {
        t.split_once(", ")
            .map_or(t.as_str(), |(_, stamp)| stamp)
            .to_owned()
    });
    let files = export(d, &nodes, kind);
    if find(&nodes, "chat_log_recycler_list").is_none() {
        d.shell("input keyevent 4")?;
    }
    let mut returned = d.nodes()?;
    // Back may only have dismissed an unsupported menu or confirmation.
    if find(&returned, "media_view_layout").is_some() {
        d.shell("input keyevent 4")?;
        returned = d.nodes()?;
    }
    let files = files?;
    let room = page(&returned, chat)?;
    for file in files {
        saved.push(copy_export(d, &file, dest, kind, sender.clone(), time.clone())?);
    }
    Ok(room)
}

pub fn run(
    d: &Device,
    chat: &str,
    filter: Option<&str>,
    photo: bool,
    last: usize,
    dest: Option<&Path>,
) -> Result<Vec<Saved>> {
    ensure!(
        filter.is_none_or(|s| !s.is_empty()),
        "file name filter must not be empty"
    );
    let dest = match dest {
        Some(dir) => dir.to_owned(),
        None => save::downloads()?,
    };
    fs::create_dir_all(&dest).context("cannot create destination directory")?;
    let dest = fs::canonicalize(dest)?;
    let mut nodes = d.attachment_room(chat)?;
    let [left, top, right, bottom] = page(&nodes, chat)?.view;
    let x = left.midpoint(right);
    let step = (bottom - top) / 2;
    if let Some(down) = find(&nodes, "scroll_down_indicator") {
        tap(d, down.rect)?;
    } else {
        // The down arrow is hidden within a screen of the newest message.
        d.shell(&format!(
            "input swipe {x} {} {x} {} 180",
            bottom - step / 3,
            top + step / 3
        ))?;
    }
    sleep(Duration::from_millis(650));
    nodes = d.nodes()?;
    ensure!(
        find(&nodes, "scroll_down_indicator").is_none(),
        "KakaoTalk did not reach the newest messages"
    );
    let mut current = page(&nodes, chat)?;
    let mut end = current.rows.len();
    let mut saved = Vec::new();
    let mut matched = 0;
    for _ in 0..12 {
        for i in (0..end).rev() {
            let row = &current.rows[i];
            if row.rect[1] <= top {
                continue;
            }
            let Some(kind) = &row.kind else { continue };
            match kind {
                Kind::File { name, .. } if photo || filter.is_some_and(|f| !name.contains(f)) => continue,
                Kind::File { name, .. } => ensure!(safe_name(name), "unsafe filename in message"),
                Kind::Photos(_) if filter.is_some() => continue,
                Kind::Photos(_) => {}
            }
            ensure!(
                row.target[3] <= bottom,
                "the attachment is covered by KakaoTalk's input area"
            );
            let result = save_row(d, chat, row, kind, &dest, &mut saved);
            let returned = if saved.is_empty() {
                result?
            } else {
                result.with_context(|| format!("saved {} attachments before Android stopped", saved.len()))?
            };
            matched += 1;
            if matched == last {
                return Ok(saved);
            }
            ensure!(
                returned.view == current.view && returned.rows.get(..i) == current.rows.get(..i),
                "the conversation changed while saving attachments"
            );
            current = returned;
        }
        if current.rows.is_empty() {
            break;
        }
        let y = top + step / 3;
        d.shell(&format!("input swipe {x} {y} {x} {} 900", y + step))?;
        let older = page(&d.nodes()?, chat)?;
        if older == current {
            break;
        }
        end = overlap(&current, &older, step)?;
        current = older;
    }
    bail!("only {matched} matching received attachments were visible in the recent Android messages")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, value: &str, rect: Rect) -> Node {
        let mut n = Node::default();
        n.id = id.into();
        n.text = value.into();
        n.rect = rect;
        n
    }

    #[test]
    fn exact_room_and_received_bubbles_only() {
        let nodes = [
            node("name", "Target", [20, 110, 90, 150]), // list pane, not the title
            node("toolbar_default_title_text", "Room", [450, 10, 590, 65]),
            node("chat_log_recycler_list", "", [400, 70, 980, 900]),
            node("bubble_root", "", [400, 80, 980, 190]),
            node("profile_layout", "", [400, 80, 460, 160]),
            node("nickname", "Sender", [475, 80, 540, 110]),
            node("bubble", "", [475, 110, 760, 190]),
            node("progress_container", "", [480, 115, 750, 185]),
            node("message", "report.txt", [490, 115, 620, 140]),
            node("txt_size", "용량  18 bytes", [490, 141, 640, 168]),
            node("thumbnail", "", [650, 116, 710, 176]),
            node("bubble_root", "", [400, 200, 980, 420]),
            node("profile_layout", "", [400, 200, 460, 260]),
            node("bubble", "", [475, 200, 760, 420]),
            node("media_container", "", [475, 200, 760, 420]),
            node("rcv", "", [475, 200, 760, 420]),
            node("thumbnail", "", [475, 200, 610, 420]),
            node("thumbnail", "", [610, 200, 760, 420]),
            node("bubble_root", "", [400, 450, 980, 690]),
            node("bubble", "", [680, 450, 970, 690]),
            node("media_container", "", [680, 450, 970, 690]),
            node("image", "사진", [680, 450, 970, 690]),
        ];
        assert!(page(&nodes, "Target").is_err());
        let p = page(&nodes, "Room").unwrap();
        assert_eq!(p.rows.len(), 3);
        assert!(matches!(p.rows[0].kind, Some(Kind::File { cached: true, .. })));
        assert_eq!(p.rows[1].sender.as_deref(), Some("Sender"));
        assert_eq!(p.rows[1].kind, Some(Kind::Photos(2)));
        assert_eq!(p.rows[2].kind, None);
    }

    #[test]
    fn clipped_top_is_not_lost_or_counted_twice() {
        let rows = |ranges: &[(i32, i32)]| Page {
            view: [0, 50, 600, 1050],
            rows: ranges
                .iter()
                .map(|&(t, b)| Bubble {
                    rect: [0, t, 600, b],
                    target: [40, t, 360, b],
                    sender: None,
                    kind: Some(Kind::Photos(1)),
                })
                .collect(),
        };
        let older = rows(&[(50, 300), (310, 700), (710, 1050)]);
        assert_eq!(overlap(&rows(&[(50, 200), (210, 600)]), &older, 500).unwrap(), 2);
        assert_eq!(overlap(&rows(&[(60, 200), (210, 600)]), &older, 500).unwrap(), 1);
    }

    #[test]
    fn mediastore_parsing_keeps_ids_and_rejects_partial_results() {
        let raw = "Row: 0 _id=10, _size=120, is_pending=0, _display_name=A, B.txt\nRow: 1 _id=11, _size=400, is_pending=1, _display_name=A, B-1.txt\n";
        let files = exports(raw).unwrap();
        assert_eq!(files[&10].name, "A, B.txt");
        assert_eq!(files[&11].bytes, 0);
        assert!(exports(&format!("{raw}Row: 2 _id=")).is_err());
        assert!(exports("Permission denied").is_err());
        assert!(exports("No result found.").unwrap().is_empty());
    }

    #[test]
    fn file_identity_and_displayed_size() {
        assert!(size_matches("용량  18 bytes", 18));
        assert!(size_matches("용량  5.98 KB", 6121));
        assert!(!size_matches("용량  10 bytes", 11));
        assert!(exported_name("자료-1.xlsx", "자료.xlsx"));
        assert!(!exported_name("자료-old.xlsx", "자료.xlsx"));
        for name in ["", "..", "../file", "dir\\file", "C:file", "name\n"] {
            assert!(!safe_name(name));
        }
    }
}
