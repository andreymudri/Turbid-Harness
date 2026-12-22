//! Pasted images: a pasted path to an image file, or an image on the clipboard (Ctrl+V), sent
//! as a base64 `image` block next to the text.

use base64::Engine as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Images larger than this are refused. The limit is on the base64 data: 10 MB on the Claude
/// API, 5 MB on Amazon Bedrock. A file of this size encodes to at most 5,000,000 bytes, so it
/// passes on both.
pub const MAX_IMAGE: u64 = 5_000_000 / 4 * 3;

/// The media type for an image file name, by extension.
pub fn media_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// When pasted text is just the path of an image file (terminals paste dropped files this way,
/// sometimes quoted or as a `file://` URL), that path.
pub fn pasted_path(text: &str) -> Option<PathBuf> {
    let t = text.trim();
    if t.contains('\n') {
        return None;
    }
    let t = t
        .strip_prefix('\'')
        .and_then(|x| x.strip_suffix('\''))
        .or_else(|| t.strip_prefix('"').and_then(|x| x.strip_suffix('"')))
        .unwrap_or(t);
    let p = match t.strip_prefix("file://") {
        // A URL: an optional `localhost` host, then a percent-encoded path.
        Some(rest) => {
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            if !rest.starts_with('/') {
                return None;
            }
            // `file:///C:/…`: the slash before a drive is not part of the path.
            let drive = cfg!(windows) && rest.as_bytes().get(2) == Some(&b':');
            path_from_bytes(percent_decode(if drive { &rest[1..] } else { rest })?)?
        }
        // A `\` before a space is an escape, but on Windows a separator.
        None if cfg!(windows) => PathBuf::from(t),
        None => PathBuf::from(t.replace("\\ ", " ")),
    };
    media_type(&p)?;
    let meta = std::fs::metadata(&p).ok()?;
    meta.is_file().then_some(p)
}

fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

#[cfg(unix)]
fn path_from_bytes(b: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    Some(PathBuf::from(std::ffi::OsString::from_vec(b)))
}

#[cfg(not(unix))]
fn path_from_bytes(b: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(b).ok().map(PathBuf::from)
}

/// The base64 `image` block for `bytes`.
pub fn block(media_type: &str, bytes: &[u8]) -> serde_json::Value {
    turbid_engine::protocol::out::image_base64(
        media_type,
        &base64::engine::general_purpose::STANDARD.encode(bytes),
    )
}

/// Read an image file as a block, refusing anything over [`MAX_IMAGE`].
pub fn load(path: &Path) -> Result<serde_json::Value, String> {
    let mt = media_type(path).ok_or("not a png, jpg, gif or webp file")?;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    if meta.len() > MAX_IMAGE {
        return Err(format!(
            "{} bytes; images over 5 MB once encoded (about 3.75 MB on disk) are not sent",
            meta.len()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(block(mt, &bytes))
}

/// A PNG on the clipboard, read through PowerShell: its data goes out as it is, so nothing
/// touches the disk.
#[cfg(windows)]
pub fn clipboard_png() -> Option<Vec<u8>> {
    const SCRIPT: &str = "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
        $i = [System.Windows.Forms.Clipboard]::GetImage(); if ($i) { \
        $m = New-Object System.IO.MemoryStream; \
        $i.Save($m, [System.Drawing.Imaging.ImageFormat]::Png); \
        $o = [Console]::OpenStandardOutput(); $o.Write($m.ToArray(), 0, $m.Length); $o.Flush() }";
    png_from(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-STA", "-Command", SCRIPT],
        Duration::from_secs(10),
    )
}

/// A PNG on the clipboard, read with `wl-paste` (Wayland) or `xclip` (X11), each given two
/// seconds. `None` when neither has one.
#[cfg(not(windows))]
pub fn clipboard_png() -> Option<Vec<u8>> {
    let tries: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
    ];
    tries
        .into_iter()
        .find_map(|(cmd, args)| png_from(cmd, args, Duration::from_secs(2)))
}

/// The PNG that `cmd` prints within `limit`, if it prints one of at most [`MAX_IMAGE`] bytes.
pub fn png_from(cmd: &str, args: &[&str], limit: Duration) -> Option<Vec<u8>> {
    let mut child = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Read while it runs: an image is bigger than the pipe buffer, so waiting for the exit
    // first would block the child on a full pipe until the deadline.
    let reader = child.stdout.take().map(|mut so| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = std::io::Read::read_to_end(
                &mut std::io::Read::take(&mut so, MAX_IMAGE + 1),
                &mut out,
            );
            out
        })
    });
    let deadline = std::time::Instant::now() + limit;
    let finished = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let out = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    // A PNG starts with its signature; anything else is an error message or nothing. A child
    // cut off at the deadline left a partial image.
    (finished && out.starts_with(b"\x89PNG\r\n\x1a\n") && out.len() as u64 <= MAX_IMAGE)
        .then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_paths_are_recognised_quoted_or_as_urls() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("shot one.PNG");
        std::fs::write(&p, b"\x89PNG\r\n\x1a\n").unwrap();
        let s = p.to_string_lossy().into_owned();
        assert_eq!(pasted_path(&s), Some(p.clone()));
        assert_eq!(pasted_path(&format!("'{s}'")), Some(p.clone()));
        // `/tmp/…`, or `/C:/…`.
        let url = if cfg!(windows) {
            format!("/{}", s.replace('\\', "/"))
        } else {
            assert_eq!(pasted_path(&s.replace(' ', "\\ ")), Some(p.clone()));
            s.clone()
        };
        assert_eq!(pasted_path(&format!("file://{url}")), Some(p.clone()));
        let encoded = format!("file://{}", url.replace(' ', "%20"));
        assert_eq!(pasted_path(&encoded), Some(p.clone()));
        assert_eq!(
            pasted_path(&format!("file://localhost{url}")),
            Some(p.clone())
        );
        assert_eq!(pasted_path("file://%zz.png"), None);
        assert_eq!(pasted_path("just some text"), None);
        assert_eq!(
            pasted_path(&d.path().join("missing.png").to_string_lossy()),
            None
        );
        let block = load(&p).unwrap();
        assert_eq!(block["source"]["media_type"], "image/png");
    }

    #[test]
    fn the_size_cap_keeps_the_base64_data_within_5_mb() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("big.png");
        let at = usize::try_from(MAX_IMAGE).unwrap();
        std::fs::write(&p, vec![0u8; at]).unwrap();
        let block = load(&p).unwrap();
        let data = block["source"]["data"].as_str().unwrap();
        assert!(data.len() <= 5_000_000, "{}", data.len());
        std::fs::write(&p, vec![0u8; at + 1]).unwrap();
        let e = load(&p).unwrap_err();
        assert!(e.contains("over 5 MB once encoded"), "{e}");
    }

    #[test]
    fn a_clipboard_image_larger_than_the_pipe_buffer_is_read_whole() {
        // 1 MiB after the signature: far past a 64 KiB pipe.
        let script = "printf '\\211PNG\\r\\n\\032\\n'; head -c 1048576 /dev/zero";
        let png = png_from("sh", &["-c", script], Duration::from_secs(5)).unwrap();
        assert_eq!(png.len(), 8 + 1_048_576);
        assert!(png_from("sh", &["-c", "echo no image"], Duration::from_secs(5)).is_none());
        assert!(png_from("no-such-clipboard-tool", &[], Duration::from_secs(1)).is_none());
    }
}
