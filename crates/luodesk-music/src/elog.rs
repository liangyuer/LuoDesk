//! Bounded, incremental reader for CloudMusic's byte-substituted playback log.
use luodesk_protocol::MusicPlayMode;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

const fn decode_table() -> [u8; 256] {
    let mut table = [0; 256];
    let mut b = 0;
    while b < 256 {
        let high = b >> 4;
        let low = b & 15;
        let hex = (high ^ ((low + 8) & 15)) & 15;
        table[b] = ((hex << 4) | ((b >> 6) << 2) | ((!high) & 3)) as u8;
        b += 1;
    }
    table
}
const DECODE_TABLE: [u8; 256] = decode_table();
const fn encode_table() -> [u8; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        table[DECODE_TABLE[i] as usize] = i as u8;
        i += 1;
    }
    table
}
const ENCODE_TABLE: [u8; 256] = encode_table();
pub const ENCODED_NEWLINE: u8 = ENCODE_TABLE[10];
const BLOCK: u64 = 1024 * 1024;

fn decode(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|&b| DECODE_TABLE[b as usize]).collect()
}

#[derive(Clone, Debug, Default)]
struct Metadata {
    song_id: Option<u64>,
    title: String,
    artist: String,
    album: String,
    duration_ms: i64,
}
impl Metadata {
    fn merge(&mut self, other: Self) {
        if other.song_id.is_some() {
            self.song_id = other.song_id;
        }
        if !other.title.is_empty() {
            self.title = other.title;
        }
        if !other.artist.is_empty() {
            self.artist = other.artist;
        }
        if !other.album.is_empty() {
            self.album = other.album;
        }
        if other.duration_ms > 0 {
            self.duration_ms = other.duration_ms;
        }
    }
}

#[derive(Clone, Debug)]
pub struct ElogSnapshot {
    pub liked: Option<bool>,
    pub play_mode: Option<MusicPlayMode>,
    pub song_id: Option<u64>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: i64,
    pub position_ms: i64,
    pub pausing: bool,
    pub ended: bool,
}

#[derive(Default)]
pub struct ElogWatcher {
    liked: Option<bool>,
    play_mode: Option<MusicPlayMode>,
    path: Option<PathBuf>,
    preloaded: bool,
    offset: u64,
    carry: Vec<u8>,
    meta: Metadata,
    pending_meta: Option<Metadata>,
    anchor: Option<(i64, i64)>,
    last_start: Option<(u64, i64)>,
    pausing: bool,
    ended: bool,
    pending_seek: Option<(i64, i64)>,
}
impl ElogWatcher {
    #[cfg(windows)]
    pub fn open_default() -> Self {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            return Self::default();
        };
        Self::new(PathBuf::from(local).join("NetEase/CloudMusic/cloudmusic.elog"))
    }

    pub fn new(path: PathBuf) -> Self {
        let mut watcher = Self {
            path: Some(path),
            ..Self::default()
        };
        let _ = watcher.preload();
        watcher
    }

    /// Only decode complete lines; the encoded tail remains intact across polls.
    fn consume(&mut self, bytes: &[u8]) {
        self.carry.extend_from_slice(bytes);
        let Some(last) = self.carry.iter().rposition(|&b| b == ENCODED_NEWLINE) else {
            return;
        };
        let complete: Vec<_> = self.carry.drain(..=last).collect();
        for encoded in complete.split(|&b| b == ENCODED_NEWLINE) {
            let decoded = decode(encoded);
            if let Ok(line) = std::str::from_utf8(&decoded) {
                let time = line_timestamp(line, super::now(), uptime_ms());
                self.apply_line(line, time);
            }
        }
    }

    pub fn preload(&mut self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut start = len;
        let mut bytes = Vec::new();
        let mut replay_start = 0;
        while start > 0 && len - start < 6 * BLOCK {
            let next = start.saturating_sub(BLOCK);
            file.seek(SeekFrom::Start(next))?;
            let mut block = vec![0; (start - next) as usize];
            file.read_exact(&mut block)?;
            block.extend_from_slice(&bytes);
            bytes = block;
            start = next;
            // Skip the first partial line unless we reached the file start.
            replay_start = if start == 0 {
                0
            } else {
                bytes
                    .iter()
                    .position(|&b| b == ENCODED_NEWLINE)
                    .map_or(bytes.len(), |i| i + 1)
            };
            let mut cursor = bytes.len();
            let mut found = None;
            for encoded in bytes[replay_start..].rsplit(|&b| b == ENCODED_NEWLINE) {
                cursor -= encoded.len();
                if cursor + encoded.len() == bytes.len() && bytes.last() != Some(&ENCODED_NEWLINE) {
                    // A start event still being written cannot replace the last
                    // complete start; retain it as carry after replay instead.
                    cursor = cursor.saturating_sub(1);
                    continue;
                }
                let line = decode(encoded);
                let line = String::from_utf8_lossy(&line);
                if found.is_none()
                    && (line.contains("playOneTrackInPlayingList")
                        || line.contains("checkPlayPrivilege"))
                {
                    found = Some(cursor);
                } else if found.is_some() {
                    // Playback is replayed from the latest start only. Restore independent
                    // menu/mode signals preceding it, newest first in the same bounded read.
                    self.play_mode = self.play_mode.or_else(|| parse_mode(&line));
                    self.liked = self.liked.or_else(|| tray_like(&line));
                    if self.play_mode.is_some() && self.liked.is_some() {
                        break;
                    }
                }
                cursor = cursor.saturating_sub(1);
            }
            if let Some(found) = found {
                replay_start = found;
                break;
            }
        }
        self.carry.clear();
        self.consume(&bytes[replay_start..]);
        self.offset = len;
        self.preloaded = true;
        Ok(())
    }

    pub fn poll(&mut self) -> io::Result<Option<ElogSnapshot>> {
        let Some(path) = &self.path else {
            return Ok(self.snapshot(super::now()));
        };
        if !self.preloaded {
            // A file absent at startup can appear later. Its first successful
            // read must still go through the bounded backward preload.
            self.preload()?;
            return Ok(self.snapshot(super::now()));
        }
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < self.offset {
            let path = self.path.clone();
            *self = Self {
                path,
                ..Self::default()
            };
            self.preload()?;
        } else {
            file.seek(SeekFrom::Start(self.offset))?;
            // Bound this read to the observed length, even while the writer appends.
            let mut bytes = Vec::new();
            file.take(len - self.offset).read_to_end(&mut bytes)?;
            self.offset += bytes.len() as u64;
            self.consume(&bytes);
        }
        Ok(self.snapshot(super::now()))
    }

    fn position(&self, t: i64) -> i64 {
        let Some((stamp, pos)) = self.anchor else {
            return 0;
        };
        let pos = if self.pausing || self.ended {
            pos
        } else {
            pos.saturating_add(t.saturating_sub(stamp).max(0))
        }
        .max(0);
        if self.meta.duration_ms > 0 {
            pos.min(self.meta.duration_ms)
        } else {
            pos
        }
    }

    pub fn note_seek(&mut self, pos_ms: i64, now_ms: i64) {
        self.pending_seek = Some((now_ms, pos_ms.max(0)));
    }

    /// Log timestamps can be rounded down to a whole second.
    pub fn belongs_to_player(&self, started_ms: i64) -> bool {
        self.anchor
            .is_some_and(|(stamp, _)| stamp.saturating_add(999) >= started_ms)
    }

    pub fn snapshot(&mut self, now_ms: i64) -> Option<ElogSnapshot> {
        self.anchor?;
        let mut position_ms = self.position(now_ms);
        if let Some((stamp, target)) = self.pending_seek {
            let expected = target.saturating_add(if self.pausing || self.ended {
                0
            } else {
                (now_ms - stamp).max(0)
            });
            if now_ms - stamp >= 2500 || position_ms.abs_diff(expected) < 1500 {
                self.pending_seek = None;
            } else {
                position_ms = expected;
            }
        }
        if self.meta.duration_ms > 0 {
            position_ms = position_ms.min(self.meta.duration_ms);
        }
        Some(ElogSnapshot {
            liked: self.liked,
            play_mode: self.play_mode,
            song_id: self.meta.song_id,
            title: self.meta.title.clone(),
            artist: self.meta.artist.clone(),
            album: self.meta.album.clone(),
            duration_ms: self.meta.duration_ms,
            position_ms,
            pausing: self.pausing,
            ended: self.ended,
        })
    }

    fn apply_line(&mut self, line: &str, t: i64) {
        if let Some(mode) = parse_mode(line) {
            self.play_mode = Some(mode);
            return;
        }
        if let Some(liked) = tray_like(line) {
            // CloudMusic logs menu differences only. The icon remains valid across
            // any number of track changes until another trayLike update arrives.
            self.liked = Some(liked);
            return;
        }
        if line.contains("playOneTrackInPlayingList") || line.contains("checkPlayPrivilege") {
            let meta = metadata(line);
            // A native resource load can switch songs between two start markers.
            // Only merge duplicates if the live metadata still belongs to that ID.
            let duplicate = self.meta.song_id == meta.song_id
                && meta.song_id.is_some_and(|id| {
                    self.last_start
                        .is_some_and(|(last, time)| id == last && t.abs_diff(time) <= 1500)
                });
            if duplicate {
                self.meta.merge(meta);
            } else {
                self.last_start = meta.song_id.map(|id| (id, t));
                self.meta = meta;
                self.anchor = Some((t, 0));
                self.pausing = false;
                self.ended = false;
                self.pending_seek = None;
                self.pending_meta = None;
            }
        } else if line.contains("native播放资源load完成，开始播放") {
            let mut meta = metadata(line);
            if let Some(pending) = self
                .pending_meta
                .take()
                .filter(|m| m.song_id.is_some() && m.song_id == meta.song_id)
            {
                let resource = meta;
                meta = pending;
                meta.merge(resource);
            }
            if meta.song_id.is_some() && meta.song_id == self.meta.song_id {
                self.meta.merge(meta);
            } else {
                self.meta = meta;
            }
            self.anchor = Some((t, 0));
            self.pausing = false;
            self.ended = false;
            self.pending_seek = None;
        } else if line.contains("\"nativePlay\"") || line.contains("\"refreshCurPlaying\"") {
            let meta = metadata(line);
            if meta.song_id.is_some() && meta.song_id == self.meta.song_id {
                self.meta.merge(meta);
            } else if let Some(pending) = self
                .pending_meta
                .as_mut()
                .filter(|pending| pending.song_id.is_some() && pending.song_id == meta.song_id)
            {
                pending.merge(meta);
            } else {
                self.pending_meta = Some(meta);
            }
        } else if let Some(flag) = event_number(line, "native播放state") {
            if flag == 1.0 || flag == 2.0 {
                if self.anchor.is_some() {
                    self.anchor = Some((t, self.position(t)));
                }
                self.pausing = flag == 2.0;
                if !self.pausing {
                    self.ended = false;
                }
            }
        } else if let Some(sec) = event_number(line, "setPlayingPosition") {
            if sec >= 0.0 && sec.is_finite() && self.anchor.is_some() {
                self.anchor = Some((t, (sec * 1000.0).round() as i64));
                self.pending_seek = None;
                self.ended = false;
            }
        } else if line.contains("onPlayEnd handle reason") {
            if self.anchor.is_some() {
                self.anchor = Some((t, self.position(t)));
            }
            self.pausing = true;
            self.ended = true;
        }
    }
}

fn parse_mode(line: &str) -> Option<MusicPlayMode> {
    let mode = if line.contains("播放模式切换") {
        line.split_once("新播放模式::")?
            .1
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '"' | ','))
            .split('"')
            .next()?
    } else if line.contains("【曙光点位】") && (line.contains("_plv") || line.contains("_pld"))
    {
        field(line, "mode")?.strip_prefix('"')?.split_once('"')?.0
    } else {
        return None;
    };
    Some(match mode {
        "playOrder" | "order" | "list" => MusicPlayMode::Order,
        "playCycle" | "circulation" => MusicPlayMode::ListLoop,
        "playOneCycle" | "single" | "one" => MusicPlayMode::SingleLoop,
        "playRandom" | "random" | "shuffle" => MusicPlayMode::Shuffle,
        _ => return None,
    })
}

fn tray_like(line: &str) -> Option<bool> {
    let menu = line.split_once("UpdateMenu:")?.1;
    // Restrict the URL to the trayLike button. Other buttons can use similar icons.
    let (before, _) = menu.split_once(r#""trayLike""#)?;
    let start = before.rfind('{')?;
    let button = serde_json::Deserializer::from_str(&menu[start..])
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    if button["id"] != "trayLike" {
        return None;
    }
    let url = button["url"].as_str()?;
    if url.contains("liked.svg") {
        Some(true)
    } else if url.contains("like.svg") {
        Some(false)
    } else {
        None
    }
}

// Parse individual JSON values, never require a complete JSON object/log line.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut rest = line;
    while let Some(i) = rest.find(&needle) {
        rest = &rest[i + needle.len()..];
        if let Some(value) = rest.trim_start().strip_prefix(':') {
            return Some(value.trim_start());
        }
    }
    None
}
fn value(line: &str, key: &str) -> Option<serde_json::Value> {
    serde_json::Deserializer::from_str(field(line, key)?)
        .into_iter()
        .next()?
        .ok()
}
fn number(line: &str, key: &str) -> Option<f64> {
    let v = value(line, key)?;
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}
fn text(line: &str, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            let raw = field(line, key)?;
            let v = value(line, key);
            if let Some(serde_json::Value::String(s)) = v {
                return Some(s);
            }
            if raw.starts_with('{') {
                return value(raw, "name")?.as_str().map(str::to_owned);
            }
            if raw.starts_with('[') {
                // Complete artist arrays can contain several names.
                if let Some(serde_json::Value::Array(items)) = v {
                    return Some(
                        items
                            .iter()
                            .filter_map(|v| v["name"].as_str())
                            .collect::<Vec<_>>()
                            .join(" / "),
                    );
                }
                return value(raw, "name")?.as_str().map(str::to_owned);
            }
            None
        })
        .unwrap_or_default()
}
fn metadata(line: &str) -> Metadata {
    let parse_u64 = |v: serde_json::Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
    Metadata {
        song_id: value(line, "songId")
            .and_then(parse_u64)
            .or_else(|| value(line, "id").and_then(parse_u64)),
        title: text(line, &["title", "name"]),
        artist: text(line, &["artist", "artists", "ar"]),
        album: text(line, &["album", "al"]),
        duration_ms: number(line, "durationMs")
            .or_else(|| number(line, "songDuration"))
            .or_else(|| number(line, "duration"))
            .unwrap_or(0.0)
            .max(0.0) as i64,
    }
}
fn event_number(line: &str, event: &str) -> Option<f64> {
    let rest = line.split_once(event)?.1.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | ':' | ',' | '=' | '[' | ']')
    });
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '-' | '+' | 'e' | 'E'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

#[cfg(windows)]
fn uptime_ms() -> i64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() as i64 }
}
#[cfg(not(windows))]
fn uptime_ms() -> i64 {
    0
}

fn line_timestamp(line: &str, now_ms: i64, uptime: i64) -> i64 {
    let wall = line
        .split('[')
        .nth(2)
        .and_then(|s| s.get(..19))
        .and_then(wall_timestamp)
        .unwrap_or(now_ms);
    let ticks = line
        .strip_prefix('[')
        .and_then(|s| s.split(']').next())
        .and_then(|s| s.split(':').nth(3))
        .and_then(|s| s.parse::<i64>().ok());
    if let Some(ticks) = ticks.filter(|&v| v >= 0 && v <= uptime) {
        let time = now_ms.saturating_sub(uptime - ticks);
        if time.abs_diff(wall) <= 5000 {
            return time;
        }
    }
    wall
}

fn wall_timestamp(s: &str) -> Option<i64> {
    let year: u16 = s.get(0..4)?.parse().ok()?;
    let month: u16 = s.get(5..7)?.parse().ok()?;
    let day: u16 = s.get(8..10)?.parse().ok()?;
    let hour: u16 = s.get(11..13)?.parse().ok()?;
    let minute: u16 = s.get(14..16)?.parse().ok()?;
    let second: u16 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    #[cfg(windows)]
    {
        use windows::Win32::{
            Foundation::{FILETIME, SYSTEMTIME},
            System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime},
        };
        let local = SYSTEMTIME {
            wYear: year,
            wMonth: month,
            wDay: day,
            wHour: hour,
            wMinute: minute,
            wSecond: second,
            ..Default::default()
        };
        let mut utc = SYSTEMTIME::default();
        let mut filetime = FILETIME::default();
        unsafe {
            TzSpecificLocalTimeToSystemTime(None, &local, &mut utc).ok()?;
            SystemTimeToFileTime(&utc, &mut filetime).ok()?;
        }
        Some(
            (((filetime.dwHighDateTime as u64) << 32 | filetime.dwLowDateTime as u64) / 10000)
                as i64
                - 11644473600000,
        )
    }
    #[cfg(not(windows))]
    {
        // Non-Windows fixtures use UTC; CloudMusic itself is Windows-only.
        let y = year as i64 - i64::from(month <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = month as i64;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
        let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
        Some((((days * 24 + hour as i64) * 60 + minute as i64) * 60 + second as i64) * 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::OpenOptions,
        io::Write,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct TempLog(PathBuf);
    impl TempLog {
        fn new(contents: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "luodesk-elog-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            file.write_all(&encode(contents.as_bytes())).unwrap();
            Self(path)
        }
        fn append(&self, contents: &str) {
            self.append_bytes(&encode(contents.as_bytes()));
        }
        fn append_bytes(&self, bytes: &[u8]) {
            OpenOptions::new()
                .append(true)
                .open(&self.0)
                .unwrap()
                .write_all(bytes)
                .unwrap();
        }
    }
    impl Drop for TempLog {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    fn encode(bytes: &[u8]) -> Vec<u8> {
        bytes.iter().map(|&b| ENCODE_TABLE[b as usize]).collect()
    }
    fn base() -> i64 {
        wall_timestamp("2026-12-01 00:00:00").unwrap()
    }
    fn line(second: u32, event: &str) -> String {
        format!(
            "[123:456:1201/0000{second:02}:0:INFO:player(42)] [2026-12-01 00:00:{second:02}] {event}\n"
        )
    }
    fn start(second: u32, id: u64) -> String {
        line(
            second,
            &format!(
                "\"playOneTrackInPlayingList\", {{\"songId\":{id},\"title\":\"中文歌曲\",\"artist\":\"歌手\",\"album\":\"专辑\",\"durationMs\":180000,\"truncated\":"
            ),
        )
    }
    fn poll(w: &mut ElogWatcher) {
        w.poll().unwrap();
    }
    fn pos(w: &mut ElogWatcher, offset: i64) -> i64 {
        w.snapshot(base() + offset).unwrap().position_ms
    }

    #[test]
    fn previous_player_log_is_not_a_live_session() {
        let mut watcher = ElogWatcher::default();
        assert!(!watcher.belongs_to_player(base()));
        watcher.apply_line(&start(1, 42), base() + 1000);
        assert!(watcher.belongs_to_player(base() + 1500));
        assert!(!watcher.belongs_to_player(base() + 2000));
    }

    #[test]
    fn modes_and_tray_buttons_only_read_the_matching_events() {
        use MusicPlayMode::*;
        for (value, mode) in [
            ("playOrder", Order),
            ("playCycle", ListLoop),
            ("playOneCycle", SingleLoop),
            ("playRandom", Shuffle),
        ] {
            assert_eq!(
                parse_mode(&format!(r#""播放模式切换","新播放模式::","{value}""#)),
                Some(mode)
            );
        }
        for (value, mode) in [
            ("order", Order),
            ("list", Order),
            ("circulation", ListLoop),
            ("single", SingleLoop),
            ("one", SingleLoop),
            ("random", Shuffle),
            ("shuffle", Shuffle),
        ] {
            for event in ["_plv", "_pld"] {
                assert_eq!(
                    parse_mode(&format!(
                        r#"【曙光点位】,{{"action":"{event}","mode":"{value}"}}"#
                    )),
                    Some(mode)
                );
            }
        }
        assert_eq!(
            parse_mode(r#"【曙光点位】,{"action":"other","mode":"single"}"#),
            None
        );
        for (icon, expected) in [
            ("like", Some(false)),
            ("unlike", Some(false)),
            ("liked", Some(true)),
            ("other", None),
        ] {
            let line = format!(
                r#"UpdateMenu:[{{"id":"other","url":"liked.svg"}},{{"id":"trayLike","url":"normalimage=\"file='menu/{icon}.svg'\""}}]"#
            );
            assert_eq!(tray_like(&line), expected);
        }
    }
    #[test]
    fn preload_recovers_controls_before_start_and_tracks_later_changes() {
        let file = TempLog::new(
            &(line(0, r#"【曙光点位】,{"action":"_pld","mode":"circulation"}"#)
                + &line(1, r#"UpdateMenu:[{"id":"trayLike","url":"liked.svg"}]"#)
                + &line(2, r#""播放模式切换","新播放模式::","playRandom""#)
                + &start(3, 1)),
        );
        let mut w = ElogWatcher::new(file.0.clone());
        let s = w.snapshot(base()).unwrap();
        assert_eq!(
            (s.liked, s.play_mode),
            (Some(true), Some(MusicPlayMode::Shuffle))
        );
        file.append(&line(
            4,
            r#"UpdateMenu:[{"id":"trayLike","url":"like.svg"}]"#,
        ));
        file.append(&line(5, r#""播放模式切换","新播放模式::","playCycle""#));
        let s = w.poll().unwrap().unwrap();
        assert_eq!(
            (s.liked, s.play_mode),
            (Some(false), Some(MusicPlayMode::ListLoop))
        );
        file.append(&start(6, 2));
        assert_eq!(w.poll().unwrap().unwrap().liked, Some(false));
    }
    #[test]
    fn unchanged_tray_heart_survives_track_changes_and_preload() {
        let file = TempLog::new(
            &(start(0, 1) + &line(1, r#"UpdateMenu:[{"id":"trayLike","url":"liked.svg"}]"#)),
        );
        let mut w = ElogWatcher::new(file.0.clone());
        for event in [
            start(2, 2),
            line(
                3,
                r#"UpdateMenu:[{"text":"Title - Artist","menu_id":"openVinylPage"}]"#,
            ),
            line(4, r#""checkPlayPrivilege",{"songId":3}"#),
            line(5, r#""native播放资源load完成，开始播放",{"songId":4}"#),
        ] {
            file.append(&event);
            assert_eq!(w.poll().unwrap().unwrap().liked, Some(true));
        }
        let mut reloaded = ElogWatcher::new(file.0.clone());
        let s = reloaded.poll().unwrap().unwrap();
        assert_eq!((s.song_id, s.liked), (Some(4), Some(true)));
        file.append(&line(
            6,
            r#"UpdateMenu:[{"id":"trayLike","url":"like.svg"}]"#,
        ));
        assert_eq!(w.poll().unwrap().unwrap().liked, Some(false));
        assert_eq!(reloaded.poll().unwrap().unwrap().liked, Some(false));
    }
    #[test]
    fn substitution_roundtrip_unicode_and_encoded_newline() {
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode(&all)), all);
        let text = "中文 UTF-8 🎵\n第二行\n";
        assert_eq!(decode(&encode(text.as_bytes())), text.as_bytes());
        assert_eq!(encode(b"\n"), [ENCODED_NEWLINE]);
        assert_ne!(ENCODED_NEWLINE, b'\n');
    }

    #[test]
    fn incremental_play_pause_resume_bidirectional_seek_carry_and_rotation() {
        let file = TempLog::new(&start(0, 17));
        let mut w = ElogWatcher::new(file.0.clone());
        assert_eq!(w.offset, std::fs::metadata(&file.0).unwrap().len());
        assert_eq!(pos(&mut w, 2000), 2000);
        let s = w.snapshot(base()).unwrap();
        assert_eq!(s.song_id, Some(17));
        assert_eq!(
            (s.title.as_str(), s.artist.as_str(), s.album.as_str()),
            ("中文歌曲", "歌手", "专辑")
        );
        assert_eq!(s.duration_ms, 180000);
        file.append(&line(
            1,
            "\"checkPlayPrivilege\", {\"songId\":17,\"title\":\"中文歌曲\"}",
        ));
        poll(&mut w);
        assert_eq!(pos(&mut w, 2000), 2000); // Duplicate must not restart playback.
        file.append(&line(2, "\"native播放state\",2"));
        poll(&mut w);
        assert_eq!(pos(&mut w, 7000), 2000);
        assert!(w.snapshot(base() + 7000).unwrap().pausing);
        file.append(&line(7, "\"native播放state\",1"));
        poll(&mut w);
        assert_eq!(pos(&mut w, 8000), 3000);
        file.append(&line(9, "\"setPlayingPosition\",42.5"));
        poll(&mut w);
        assert_eq!(pos(&mut w, 9000), 42500);
        file.append(&line(10, "\"setPlayingPosition\",3.25"));
        poll(&mut w);
        assert_eq!(pos(&mut w, 10000), 3250);
        file.append(&line(11, "\"setPlayingPosition\",0"));
        poll(&mut w);
        assert_eq!(pos(&mut w, 11000), 0);

        let raw = line(
            12,
            "\"refreshCurPlaying\", {\"songId\":17,\"title\":\"新标题\"}",
        );
        let split = raw.find('新').unwrap() + 1; // Split *inside* a UTF-8 character.
        let bytes = encode(raw.as_bytes());
        file.append_bytes(&bytes[..split]);
        poll(&mut w);
        assert!(!w.carry.is_empty());
        assert_eq!(w.snapshot(base() + 12000).unwrap().title, "中文歌曲");
        file.append_bytes(&bytes[split..]);
        poll(&mut w);
        assert!(w.carry.is_empty());
        assert_eq!(w.snapshot(base() + 12000).unwrap().title, "新标题");
        assert_eq!(pos(&mut w, 12000), 1000); // Metadata does not reset anchor.

        w.note_seek(50000, base() + 12000);
        assert_eq!(pos(&mut w, 12000), 50000);
        assert_eq!(pos(&mut w, 12500), 50500);
        file.append(&line(13, "\"setPlayingPosition\",50.5"));
        poll(&mut w);
        assert!(w.pending_seek.is_none());
        assert_eq!(pos(&mut w, 13000), 50500);
        w.note_seek(51500, base() + 13000);
        assert_eq!(pos(&mut w, 13000), 50500);
        assert!(w.pending_seek.is_none()); // Close enough confirms without a log event.
        w.note_seek(80000, base() + 13000);
        assert_eq!(pos(&mut w, 15499), 82499);
        assert_eq!(pos(&mut w, 15500), 53000);
        assert!(w.pending_seek.is_none());

        file.append(&line(16, "\"onPlayEnd handle reason\",0"));
        poll(&mut w);
        assert!(w.snapshot(base() + 17000).unwrap().ended);
        assert_eq!(pos(&mut w, 20000), 53500);
        w.note_seek(80000, base() + 20000);
        file.append_bytes(&encode("partial".as_bytes()));
        poll(&mut w);
        std::fs::write(&file.0, encode(start(20, 23).as_bytes())).unwrap();
        poll(&mut w);
        let reset = w.snapshot(base() + 20000).unwrap();
        assert_eq!(reset.song_id, Some(23));
        assert_eq!(reset.position_ms, 0);
        assert!(!reset.pausing && !reset.ended);
        assert!(w.pending_seek.is_none() && w.carry.is_empty());
    }

    #[test]
    fn rapid_resource_switch_and_return_never_merge_the_other_duration() {
        let mut watcher = ElogWatcher::default();
        watcher.apply_line(
            r#""playOneTrackInPlayingList",{"songId":1,"durationMs":135000}"#,
            1000,
        );
        watcher.apply_line(
            r#""native播放资源load完成，开始播放",{"songId":2,"songDuration":240000}"#,
            1300,
        );
        assert_eq!(watcher.snapshot(1300).unwrap().duration_ms, 240000);
        watcher.apply_line(r#""checkPlayPrivilege",{"songId":1}"#, 1500);
        let back = watcher.snapshot(1500).unwrap();
        assert_eq!(
            (back.song_id, back.duration_ms, back.position_ms),
            (Some(1), 0, 0)
        );
        watcher.apply_line(r#""native播放资源load完成，开始播放",{"songId":3}"#, 1600);
        assert_eq!(watcher.snapshot(1600).unwrap().duration_ms, 0);
    }
    #[test]
    fn pending_metadata_resource_start_and_metadata_never_reset_anchor() {
        let file = TempLog::new(&start(0, 1));
        let mut w = ElogWatcher::new(file.0.clone());
        file.append(&line(2, "\"nativePlay\", {\"songId\":2,\"title\":\"第二首\",\"artists\":[{\"name\":\"甲\"},{\"name\":\"乙\"}],\"album\":{\"name\":\"唱片\"}}"));
        poll(&mut w);
        assert_eq!(w.snapshot(base() + 2000).unwrap().song_id, Some(1));
        assert_eq!(pos(&mut w, 2000), 2000);
        file.append(&line(
            3,
            "\"native播放资源load完成，开始播放\", {\"songId\":2,\"songDuration\":90000}",
        ));
        poll(&mut w);
        let s = w.snapshot(base() + 4000).unwrap();
        assert_eq!(s.song_id, Some(2));
        assert_eq!(
            (s.title.as_str(), s.artist.as_str(), s.album.as_str()),
            ("第二首", "甲 / 乙", "唱片")
        );
        assert_eq!((s.duration_ms, s.position_ms), (90000, 1000));
        file.append(&line(
            4,
            "\"nativePlay\", {\"songId\":2,\"title\":\"补充元数据\"}",
        ));
        poll(&mut w);
        assert_eq!(pos(&mut w, 5000), 2000);
    }

    #[test]
    fn preload_replays_latest_start_and_retains_incomplete_tail() {
        let file = TempLog::new(
            &(start(0, 1)
                + &line(2, "\"setPlayingPosition\",70")
                + &start(5, 2)
                + &line(7, "\"setPlayingPosition\",4")),
        );
        let partial = line(8, "\"native播放state\",2");
        let bytes = encode(partial.as_bytes());
        file.append_bytes(&bytes[..bytes.len() - 1]);
        let mut w = ElogWatcher::new(file.0.clone());
        assert_eq!(w.snapshot(base() + 7000).unwrap().song_id, Some(2));
        assert_eq!(pos(&mut w, 7000), 4000);
        assert!(!w.carry.is_empty());
        file.append_bytes(&bytes[bytes.len() - 1..]);
        poll(&mut w);
        assert_eq!(pos(&mut w, 20000), 5000);
    }

    #[test]
    fn incomplete_start_at_preload_keeps_previous_track_until_newline() {
        let file = TempLog::new(&start(0, 1));
        let bytes = encode(start(5, 2).as_bytes());
        file.append_bytes(&bytes[..bytes.len() - 1]);
        let mut w = ElogWatcher::new(file.0.clone());
        assert_eq!(w.snapshot(base() + 4000).unwrap().song_id, Some(1));
        file.append_bytes(&bytes[bytes.len() - 1..]);
        poll(&mut w);
        assert_eq!(w.snapshot(base() + 6000).unwrap().song_id, Some(2));
        assert_eq!(pos(&mut w, 6000), 1000);
    }

    #[test]
    fn preload_crosses_block_boundary_but_never_reads_more_than_six_megabytes() {
        let file = TempLog::new(&start(0, 1));
        let mut filler = vec![ENCODE_TABLE[b'x' as usize]; BLOCK as usize];
        for chunk in filler.chunks_mut(1024) {
            *chunk.last_mut().unwrap() = ENCODED_NEWLINE;
        }
        for _ in 0..7 {
            file.append_bytes(&filler);
        }
        let w = ElogWatcher::new(file.0.clone());
        assert!(w.anchor.is_none()); // The old start is outside the scan budget.
        let mut late = ElogWatcher {
            path: Some(file.0.clone()),
            ..Default::default()
        };
        poll(&mut late);
        assert!(late.anchor.is_none()); // Also bounded if the first open was delayed.
        file.append(&start(1, 2));
        // Ensure the latest start straddles the first backward block boundary.
        file.append_bytes(&filler[..filler.len() - 50]);
        file.append(&line(2, "\"setPlayingPosition\",12"));
        let mut w = ElogWatcher::new(file.0.clone());
        assert_eq!(w.snapshot(base() + 2000).unwrap().song_id, Some(2));
        assert_eq!(pos(&mut w, 2000), 12000);
    }

    #[test]
    fn timestamps_use_uptime_with_wall_clock_fallback() {
        let header = "[123:456:1201/000000:10000:INFO:player(1)] [2026-12-01 00:00:00] event";
        assert_eq!(line_timestamp(header, base() + 11234, 20000), base() + 1234);
        assert_eq!(line_timestamp(header, base() + 100000, 20000), base());
        assert_eq!(line_timestamp("broken", 12345, 20000), 12345);
        assert!(wall_timestamp("invalid").is_none());
    }
}
