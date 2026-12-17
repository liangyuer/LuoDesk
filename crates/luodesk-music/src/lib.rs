//! LRC/YRC lyrics and a real Windows system-media transport bridge.
use luodesk_core::StateStore;
use luodesk_protocol::*;
use luodesk_storage::Storage;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
mod cover;
mod elog;
mod netease;
#[cfg(any(windows, test))]
mod orpheus;
mod playlist;
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
fn error(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(ErrorCode::AgentUnavailable, e.to_string())
}
fn timestamp(s: &str) -> Option<i64> {
    let (m, sec) = s.split_once(':')?;
    let minutes = m.parse::<i64>().ok()?;
    let seconds = sec.parse::<f64>().ok()?;
    if minutes < 0 || !seconds.is_finite() || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    minutes
        .checked_mul(60000)?
        .checked_add((seconds * 1000.0).round() as i64)
}
pub fn parse_lrc(raw: &str) -> Vec<LyricLine> {
    let offset = raw
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("[offset:")?
                .strip_suffix(']')?
                .parse::<i64>()
                .ok()
        })
        .unwrap_or(0);
    let mut lines = Vec::new();
    for line in raw.lines() {
        let mut rest = line.trim();
        let mut times = Vec::new();
        while let Some(after) = rest.strip_prefix('[') {
            let Some((tag, tail)) = after.split_once(']') else {
                break;
            };
            if let Some(time) = timestamp(tag) {
                times.push(time.saturating_add(offset).max(0));
            }
            rest = tail;
        }
        for start in times {
            lines.push(LyricLine {
                start_ms: start,
                end_ms: None,
                text: rest.into(),
                translated_text: None,
                romanized_text: None,
                words: None,
                is_background: None,
            });
        }
    }
    lines.sort_by_key(|l| l.start_ms);
    for i in 0..lines.len().saturating_sub(1) {
        lines[i].end_ms = Some(lines[i + 1].start_ms);
    }
    lines
}
pub fn parse_yrc(raw: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let Some(after) = line.trim().strip_prefix('[') else {
            continue;
        };
        let Some((timing, mut rest)) = after.split_once(']') else {
            continue;
        };
        let Some((start, dur)) = timing.split_once(',') else {
            continue;
        };
        let (Ok(start), Ok(dur)) = (start.parse::<i64>(), dur.parse::<i64>()) else {
            continue;
        };
        if start < 0 || dur < 0 {
            continue;
        }
        let mut words = Vec::new();
        while let Some(after) = rest.strip_prefix('(') {
            let Some((timing, tail)) = after.split_once(')') else {
                break;
            };
            let values: Vec<_> = timing.split(',').collect();
            if values.len() < 2 {
                break;
            }
            let (Ok(ws), Ok(wd)) = (values[0].parse::<i64>(), values[1].parse::<i64>()) else {
                break;
            };
            let next = tail.find('(').unwrap_or(tail.len());
            let text = &tail[..next];
            if ws >= 0 && wd >= 0 {
                words.push(LyricWord {
                    start_ms: ws,
                    end_ms: ws.saturating_add(wd),
                    text: text.into(),
                });
            }
            rest = &tail[next..];
        }
        if !words.is_empty() {
            lines.push(LyricLine {
                start_ms: start,
                end_ms: Some(start.saturating_add(dur)),
                text: words.iter().map(|w| w.text.as_str()).collect(),
                translated_text: None,
                romanized_text: None,
                words: Some(words),
                is_background: None,
            });
        }
    }
    lines.sort_by_key(|l| l.start_ms);
    lines
}
pub fn parse_lyrics(track: &str, lrc: &str, yrc: &str, translated: &str) -> MusicLyrics {
    parse_lyrics_full(track, lrc, yrc, translated, "", "", "")
}

// Both timelines are sorted. Reserve exact and then closest pairs first so an
// earlier approximate cue cannot take a later cue's exact match.
fn align_text(
    lines: &mut [LyricLine],
    raw: &str,
    field: fn(&mut LyricLine) -> &mut Option<String>,
) {
    const WINDOW_MS: i64 = 600;
    let cues = parse_lrc(raw);
    let mut candidates = Vec::new();
    for (cue_index, cue) in cues.iter().enumerate() {
        if cue.text.trim().is_empty() {
            continue;
        }
        let first = lines.partition_point(|l| l.start_ms < cue.start_ms - WINDOW_MS);
        for (index, line) in lines.iter().enumerate().skip(first) {
            let distance = line.start_ms.abs_diff(cue.start_ms);
            if distance > WINDOW_MS as u64 {
                break;
            }
            candidates.push((distance, index, cue_index));
        }
    }
    candidates.sort_unstable();
    let mut used = vec![false; cues.len()];
    for (_, index, cue_index) in candidates {
        let slot = field(&mut lines[index]);
        if !used[cue_index] && slot.is_none() {
            *slot = Some(cues[cue_index].text.trim().to_owned());
            used[cue_index] = true;
        }
    }
}

fn has_translation(lines: &[LyricLine]) -> bool {
    lines.iter().any(|line| {
        line.translated_text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
    })
}

fn parse_lyrics_full(
    track: &str,
    lrc: &str,
    yrc: &str,
    tlyric: &str,
    ytlrc: &str,
    romalrc: &str,
    yromalrc: &str,
) -> MusicLyrics {
    let mut lines = parse_yrc(yrc);
    let has_word_timings = !lines.is_empty();
    if !has_word_timings {
        lines = parse_lrc(lrc);
    }
    fn preferred<'a>(word_timed: bool, normal: &'a str, word: &'a str) -> &'a str {
        let (first, fallback) = if word_timed {
            (word, normal)
        } else {
            (normal, word)
        };
        if first.trim().is_empty() {
            fallback
        } else {
            first
        }
    }
    let translated = preferred(has_word_timings, tlyric, ytlrc);
    let romanized = preferred(has_word_timings, romalrc, yromalrc);
    align_text(&mut lines, translated, |l| &mut l.translated_text);
    align_text(&mut lines, romanized, |l| &mut l.romanized_text);
    MusicLyrics {
        track_key: track.into(),
        source: if has_word_timings {
            LyricsSource::NeteaseYrc
        } else if !lines.is_empty() {
            LyricsSource::NeteaseLrc
        } else {
            LyricsSource::None
        },
        has_word_timings,
        has_translation: has_translation(&lines),
        lines,
        raw_lrc: Some(lrc.into()),
        raw_yrc: if yrc.is_empty() {
            None
        } else {
            Some(yrc.into())
        },
        raw_translated_lrc: if translated.trim().is_empty() {
            None
        } else {
            Some(translated.into())
        },
    }
}
fn artist(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        s.into()
    } else {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["name"].as_str())
            .collect::<Vec<_>>()
            .join(" / ")
    }
}
pub fn match_song_id(value: &Value, title: &str, artist_name: &str, album: &str) -> Option<u64> {
    fn collect<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
        match v {
            Value::Object(o) => {
                if o.contains_key("id") || o.contains_key("song_id") {
                    out.push(v);
                }
                for x in o.values() {
                    collect(x, out);
                }
            }
            Value::Array(a) => {
                for x in a {
                    collect(x, out);
                }
            }
            _ => {}
        }
    }
    let mut candidates = Vec::new();
    collect(value, &mut candidates);
    let mut ids = std::collections::BTreeSet::new();
    for v in candidates {
        let name = v["name"]
            .as_str()
            .or(v["title"].as_str())
            .unwrap_or_default();
        let ar = artist(
            v.get("artists")
                .or(v.get("ar"))
                .or(v.get("artist"))
                .unwrap_or(&Value::Null),
        );
        let al = v["album"]["name"]
            .as_str()
            .or(v["al"]["name"].as_str())
            .or(v["album"].as_str())
            .unwrap_or_default();
        let album_matches = album.is_empty() || al == album;
        if name == title
            && ar == artist_name
            && album_matches
            && let Some(id) = v["song_id"].as_u64().or(v["id"].as_u64())
        {
            ids.insert(id);
        }
    }
    if ids.len() == 1 {
        ids.first().copied()
    } else {
        None
    }
}
pub fn playing_list_song_id(title: &str, artist: &str, album: &str) -> Option<u64> {
    playlist::match_id(&playlist::Playlist::local().read()?, title, artist, album)
}
#[derive(Clone)]
pub struct LyricsService {
    storage: Storage,
    client: reqwest::Client,
}
impl LyricsService {
    pub fn new(storage: Storage) -> Self {
        Self {
            storage,
            client: reqwest::Client::new(),
        }
    }
    pub async fn search_song_id(&self, title: &str, artist_name: &str) -> Option<(u64, i64)> {
        if title.trim().is_empty() {
            return None;
        }
        let query = if artist_name.trim().is_empty() {
            title.trim().to_string()
        } else {
            format!("{} {}", title.trim(), artist_name.trim())
        };
        let v: Value = self
            .client
            .get("https://music.163.com/api/search/get/web")
            .header("Referer", "https://music.163.com/")
            .query(&[("s", query), ("type", "1".into()), ("limit", "5".into())])
            .timeout(std::time::Duration::from_secs(6))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let songs = v["result"]["songs"].as_array()?;
        for song in songs {
            let name = song["name"].as_str().unwrap_or_default();
            let ar = artist(song.get("artists").unwrap_or(&Value::Null));
            if name.eq_ignore_ascii_case(title)
                && (artist_name.is_empty()
                    || ar.to_lowercase().contains(&artist_name.to_lowercase()))
                && let Some(id) = song["id"].as_u64()
            {
                let dur = song["duration"].as_i64().unwrap_or(0);
                return Some((id, dur));
            }
        }
        songs
            .first()
            .and_then(|song| Some((song["id"].as_u64()?, song["duration"].as_i64().unwrap_or(0))))
    }
    async fn song_duration(&self, id: u64) -> Option<(u64, i64)> {
        let response: Value = self
            .client
            .get("https://music.163.com/api/song/detail")
            .header("Referer", "https://music.163.com/")
            .query(&[("id", id.to_string()), ("ids", format!("[{id}]"))])
            .timeout(std::time::Duration::from_secs(6))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        let song = response["songs"]
            .as_array()?
            .iter()
            .find(|s| s["id"].as_u64() == Some(id))?;
        Some((id, song["duration"].as_i64()?))
    }

    pub async fn get(&self, track: &str, song_id: u64) -> ApiResult<MusicLyrics> {
        self.get_or_refresh(track, song_id, self.fetch(track, song_id))
            .await
    }

    async fn get_or_refresh(
        &self,
        track: &str,
        song_id: u64,
        fetch: impl Future<Output = ApiResult<MusicLyrics>>,
    ) -> ApiResult<MusicLyrics> {
        // Only mark a definitive negative response. Offline attempts can retry
        // next playback, while untranslated YRC songs need just one upgrade probe.
        let checked_key = format!("lyrics:ytv-v1:{track}");
        let cached = self.storage.lyrics(track.into()).await.map_err(error)?;
        if let Some(mut old) = cached {
            let raw = old.raw_translated_lrc.as_deref().unwrap_or_default();
            let has_text = has_translation(&old.lines);
            let stale = (!old.has_translation || !has_text)
                && (old.has_word_timings || !raw.trim().is_empty());
            if !stale
                || self
                    .storage
                    .get(checked_key.clone())
                    .await
                    .map_err(error)?
                    .as_deref()
                    == Some(&song_id.to_string())
            {
                old.has_translation = has_text;
                old.source = LyricsSource::Cache;
                return Ok(old);
            }
            let fresh = match fetch.await {
                Ok(lyrics) if lyrics.has_translation => return self.save(lyrics, song_id).await,
                other => other.ok(),
            };
            // A failed request or an incomplete API response must never discard
            // existing lyrics. The original translation may just need realignment.
            if old.lines.is_empty() {
                old = parse_lyrics(
                    track,
                    old.raw_lrc.as_deref().unwrap_or_default(),
                    old.raw_yrc.as_deref().unwrap_or_default(),
                    raw,
                );
            } else {
                for line in &mut old.lines {
                    line.translated_text = None;
                }
                align_text(&mut old.lines, raw, |line| &mut line.translated_text);
                old.has_translation = has_translation(&old.lines);
            }
            // Preserve the cached timeline even if only romanization was added.
            let mut added_romanization = false;
            if let Some(lyrics) = &fresh
                && old
                    .lines
                    .iter()
                    .map(|l| l.start_ms)
                    .eq(lyrics.lines.iter().map(|l| l.start_ms))
            {
                for (line, new) in old.lines.iter_mut().zip(&lyrics.lines) {
                    if line.romanized_text.is_none() && new.romanized_text.is_some() {
                        line.romanized_text.clone_from(&new.romanized_text);
                        added_romanization = true;
                    }
                }
            }
            if old.has_translation || added_romanization {
                old = self.save(old, song_id).await?;
            }
            if !old.has_translation && fresh.is_some() {
                self.storage
                    .set(checked_key, song_id.to_string())
                    .await
                    .map_err(error)?;
            }
            old.source = LyricsSource::Cache;
            return Ok(old);
        }
        let lyrics = self.save(fetch.await?, song_id).await?;
        if !lyrics.has_translation
            && (lyrics.has_word_timings || lyrics.raw_translated_lrc.is_some())
        {
            self.storage
                .set(checked_key, song_id.to_string())
                .await
                .map_err(error)?;
        }
        Ok(lyrics)
    }

    async fn fetch(&self, track: &str, song_id: u64) -> ApiResult<MusicLyrics> {
        let v: Value = self
            .client
            .get("https://music.163.com/api/song/lyric")
            .header("Referer", "https://music.163.com/")
            .query(&[
                ("id", song_id.to_string()),
                ("lv", "-1".into()),
                ("kv", "-1".into()),
                ("tv", "-1".into()),
                ("yv", "-1".into()),
                ("ytv", "-1".into()),
                ("rv", "-1".into()),
                ("yrv", "-1".into()),
            ])
            .timeout(std::time::Duration::from_secs(8))
            .send()
            .await
            .map_err(error)?
            .error_for_status()
            .map_err(error)?
            .json()
            .await
            .map_err(error)?;
        if v["code"].as_i64() != Some(200) {
            return Err(error("网易云音乐歌词请求失败"));
        }
        Ok(parse_lyrics_full(
            track,
            v["lrc"]["lyric"].as_str().unwrap_or_default(),
            v["yrc"]["lyric"].as_str().unwrap_or_default(),
            v["tlyric"]["lyric"].as_str().unwrap_or_default(),
            v["ytlrc"]["lyric"].as_str().unwrap_or_default(),
            v["romalrc"]["lyric"].as_str().unwrap_or_default(),
            v["yromalrc"]["lyric"].as_str().unwrap_or_default(),
        ))
    }

    async fn save(&self, lyrics: MusicLyrics, song_id: u64) -> ApiResult<MusicLyrics> {
        self.storage
            .cache_lyrics(lyrics.clone(), Some(song_id), now())
            .await
            .map_err(error)?;
        Ok(lyrics)
    }
}
pub fn music_event(previous: &MusicState, current: &MusicState) -> Option<DomainEvent> {
    if previous.track_key != current.track_key
        || previous.source_app != current.source_app
        || previous.connected != current.connected
        || previous.title != current.title
        || previous.artist != current.artist
        || previous.album != current.album
        || previous.cover_url != current.cover_url
        || previous.song_id != current.song_id
        || previous.liked != current.liked
        || previous.play_mode != current.play_mode
        || previous.playlist_count != current.playlist_count
        || previous.duration_ms != current.duration_ms
        || previous.lyrics.is_some() != current.lyrics.is_some()
    {
        return Some(DomainEvent::MusicChanged {
            music: current.clone(),
        });
    }
    if previous.playback_state != current.playback_state {
        if current.playback_state == PlaybackState::Paused {
            return Some(DomainEvent::MusicPaused {
                track_key: current.track_key.clone(),
                position_ms: current.position_ms,
                server_timestamp_ms: current.server_timestamp_ms,
            });
        }
        return Some(DomainEvent::MusicChanged {
            music: current.clone(),
        });
    }
    let elapsed = (current.server_timestamp_ms - previous.server_timestamp_ms).max(0) as f64;
    let mut expected = previous
        .position_ms
        .saturating_add((elapsed * previous.playback_rate) as i64);
    if previous.duration_ms > 0 {
        expected = expected.min(previous.duration_ms);
    }
    if current.position_ms.abs_diff(expected) > 400 {
        current
            .track_key
            .as_ref()
            .map(|track| DomainEvent::MusicProgressUpdated {
                track_key: track.clone(),
                position_ms: current.position_ms,
                duration_ms: current.duration_ms,
                playback_rate: current.playback_rate,
                server_timestamp_ms: current.server_timestamp_ms,
            })
    } else {
        None
    }
}
#[derive(Default)]
struct PlaybackClock {
    track_key: Option<String>,
    last_raw_smtc_pos_ms: i64,
    estimated_pos_ms: i64,
    last_tick_ms: i64,
    last_seek_ms: Option<i64>,
    stale_timeline: Option<(i64, i64)>,
}

impl PlaybackClock {
    fn sync_authoritative(
        &mut self,
        track_key: Option<&str>,
        position_ms: i64,
        now_ms: i64,
    ) -> i64 {
        if self.track_key.as_deref() == track_key
            && self.last_seek_ms.is_some_and(|seek| now_ms < seek)
        {
            // An SMTC sample taken before a concurrent tablet seek must not
            // overwrite the optimistic position published by control().
            return self.estimated_pos_ms;
        }
        self.track_key = track_key.map(str::to_owned);
        self.last_raw_smtc_pos_ms = position_ms.max(0);
        self.estimated_pos_ms = position_ms.max(0);
        self.last_tick_ms = now_ms;
        self.last_seek_ms = None;
        self.stale_timeline = None;
        self.estimated_pos_ms
    }

    fn sync(
        &mut self,
        track_key: Option<&str>,
        raw_pos_ms: i64,
        duration_ms: i64,
        state: PlaybackState,
        now_ms: i64,
    ) -> i64 {
        let raw_pos_ms = raw_pos_ms.max(0);
        let same_track = self.track_key.as_deref() == track_key && track_key.is_some();
        let still_stale = self.stale_timeline.is_some_and(|(pos, since)| {
            now_ms - since <= 3000 && raw_pos_ms > 5000 && raw_pos_ms.abs_diff(pos) <= 3000
        });
        if !same_track {
            // SMTC may change the title before its timeline, even while that
            // timeline is still advancing across multiple rapid switches.
            self.stale_timeline = (self.track_key.is_some()
                && track_key.is_some()
                && raw_pos_ms > 5000
                && (still_stale || raw_pos_ms.abs_diff(self.estimated_pos_ms) <= 3000))
                .then_some((raw_pos_ms, now_ms));
            self.track_key = track_key.map(str::to_owned);
            self.last_seek_ms = None;
            self.estimated_pos_ms = if self.stale_timeline.is_some() {
                0
            } else {
                raw_pos_ms
            };
        } else if self.last_seek_ms.is_some_and(|seek| now_ms < seek) {
            return self.estimated_pos_ms;
        } else if !still_stale && raw_pos_ms != self.last_raw_smtc_pos_ms {
            // A transition to zero is meaningful. Repeated zeros, like
            // other frozen SMTC readings, still need local interpolation.
            self.stale_timeline = None;
            self.estimated_pos_ms = raw_pos_ms;
        } else if state == PlaybackState::Playing {
            let delta = (now_ms - self.last_tick_ms).clamp(0, 10_000);
            self.estimated_pos_ms = self.estimated_pos_ms.saturating_add(delta);
        }
        self.last_raw_smtc_pos_ms = raw_pos_ms;
        if duration_ms > 0 {
            self.estimated_pos_ms = self.estimated_pos_ms.min(duration_ms);
        }
        self.last_tick_ms = now_ms;
        self.estimated_pos_ms
    }

    fn seek(&mut self, pos_ms: i64, now_ms: i64) {
        self.last_seek_ms = Some(now_ms);
        self.stale_timeline = None;
        self.estimated_pos_ms = pos_ms.max(0);
        self.last_tick_ms = now_ms;
    }
}

/// Duration evidence is scoped to one SMTC track, including gaps while
/// CloudMusic rewrites playingList or flushes its log.
#[derive(Default)]
struct TrackTimeline {
    previous_id: Option<u64>,
    local_id: Option<u64>,
    elog_ms: i64,
    playlist_ms: i64,
    resolved: Option<(u64, i64)>,
}

impl TrackTimeline {
    fn apply_local<'a>(
        &mut self,
        current: &mut MusicState,
        queue: &[MusicPlaylistTrack],
        log: Option<&'a elog::ElogSnapshot>,
    ) -> Option<&'a elog::ElogSnapshot> {
        let mut entry = playlist::lookup(
            queue,
            current.song_id.or(self.local_id),
            &current.title,
            &current.artist,
            &current.album,
        );
        current.song_id = current
            .song_id
            .or(self.local_id)
            .or_else(|| entry.map(|t| t.song_id));
        let matched = log.filter(|snapshot| {
            // An ID-only event for the last song is common before the next
            // start marker arrives. Never adopt it for the new title.
            !(current.song_id.is_none()
                && self.previous_id.is_some()
                && snapshot.song_id == self.previous_id)
                && elog_matches(current, snapshot)
        });
        if let Some(snapshot) = matched {
            current.song_id = snapshot.song_id.or(current.song_id);
            if snapshot.duration_ms > 0 {
                self.elog_ms = snapshot.duration_ms;
            }
            if entry.is_none()
                && let Some(id) = current.song_id
            {
                entry = queue.iter().find(|t| t.song_id == id);
            }
        }
        if let Some(track) = entry
            && track.duration_ms > 0
        {
            self.playlist_ms = track.duration_ms;
        }
        self.local_id = current.song_id;
        current.song_id = self.song_id();
        matched
    }

    fn song_id(&self) -> Option<u64> {
        self.local_id.or_else(|| self.resolved.map(|(id, _)| id))
    }

    fn duration(&self, smtc_ms: i64) -> i64 {
        let resolved = self
            .resolved
            .filter(|(id, _)| Some(*id) == self.song_id())
            .map_or(0, |(_, ms)| ms);
        [self.elog_ms, self.playlist_ms, resolved, smtc_ms]
            .into_iter()
            .find(|ms| *ms > 0)
            .unwrap_or_default()
    }
}

const FAST_WINDOW: std::time::Duration = std::time::Duration::from_millis(2500);

#[derive(Default)]
struct Controls {
    likes: netease::Cache,
    pending_mode: Option<(MusicPlayMode, std::time::Instant)>,
}

#[derive(Clone)]
pub struct MusicService {
    state: StateStore,
    lyrics: LyricsService,
    controller: Arc<dyn MediaController>,
    clock: Arc<Mutex<PlaybackClock>>,
    elog: Arc<Mutex<elog::ElogWatcher>>,
    playlist: Arc<playlist::Playlist>,
    client: Option<Arc<netease::Client>>,
    controls: Arc<Mutex<Controls>>,
    like_writes: Arc<tokio::sync::Mutex<()>>,
    commands: Arc<tokio::sync::Mutex<()>>,
    refresh: Arc<tokio::sync::Notify>,
}
pub trait MediaController: Send + Sync {
    fn control(&self, payload: MusicControlPayload) -> ApiResult<()>;
}
struct NativeController {
    #[cfg(windows)]
    state: StateStore,
}

#[cfg(any(windows, test))]
fn should_send_like_shortcut(
    current: &MusicState,
    payload: &MusicControlPayload,
) -> ApiResult<bool> {
    // A global shortcut can only affect the song playing at dispatch time.
    if current.song_id.is_none() || payload.song_id != current.song_id {
        return Err(netease::login_error());
    }
    Ok(current.liked != payload.liked)
}

impl MediaController for NativeController {
    fn control(&self, payload: MusicControlPayload) -> ApiResult<()> {
        #[cfg(windows)]
        {
            match payload.action {
                MusicAction::Seek => {
                    let position_ms = payload.position_ms.ok_or_else(|| {
                        ApiError::new(ErrorCode::InvalidArgument, "seek requires positionMs")
                    })?;
                    smtc::control(payload, || orpheus::seek(position_ms))
                }
                MusicAction::SetPlayMode => {
                    orpheus::set_play_mode(payload.play_mode.expect("validated mode"))
                }
                MusicAction::PlayTrack => {
                    let id = payload.song_id.expect("validated song ID");
                    orpheus::play_track(id, self.state.snapshot().music.song_id == Some(id))
                }
                MusicAction::ToggleLike => {
                    // A configured but invalid session must not silently switch to keyboard input.
                    if std::env::var_os("LUODESK_NETEASE_COOKIE").is_some_and(|v| !v.is_empty()) {
                        return Err(netease::login_error());
                    }
                    orpheus::ensure_running()?;
                    if should_send_like_shortcut(&self.state.snapshot().music, &payload)? {
                        orpheus::send_like_shortcut()?;
                    }
                    Ok(())
                }
                action => smtc::control(payload, || {
                    orpheus::transport(action, self.state.snapshot().music.playback_state)
                }),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = payload;
            Err(error("Windows SMTC is unavailable on this OS"))
        }
    }
}
impl MusicService {
    pub fn new(state: StateStore, storage: Storage) -> Self {
        let controller = Arc::new(NativeController {
            #[cfg(windows)]
            state: state.clone(),
        });
        let mut service = Self::with_controller(state, storage, controller);
        service.playlist = playlist::Playlist::local();
        service.client = netease::Client::configured().map(Arc::new);
        #[cfg(windows)]
        {
            *service.elog.lock().expect("elog lock") = elog::ElogWatcher::open_default();
        }
        service
    }
    pub fn with_controller(
        state: StateStore,
        storage: Storage,
        controller: Arc<dyn MediaController>,
    ) -> Self {
        Self {
            state,
            lyrics: LyricsService::new(storage),
            controller,
            clock: Arc::default(),
            // Injected controllers never read local CloudMusic files or credentials.
            elog: Arc::default(),
            playlist: Arc::default(),
            client: None,
            controls: Arc::default(),
            like_writes: Arc::default(),
            commands: Arc::default(),
            refresh: Arc::default(),
        }
    }
    pub fn playlist(&self) -> MusicPlaylistResponse {
        self.playlist.response(self.state.snapshot().music.song_id)
    }

    fn publish_change(&self, music: MusicState) {
        self.state
            .set_music(music.clone(), Some(DomainEvent::MusicChanged { music }));
    }

    async fn dispatch(&self, p: MusicControlPayload) -> ApiResult<()> {
        let refresh = matches!(
            p.action,
            MusicAction::Play
                | MusicAction::Pause
                | MusicAction::Toggle
                | MusicAction::Next
                | MusicAction::Previous
                | MusicAction::PlayTrack
        );
        let controller = self.controller.clone();
        tokio::task::spawn_blocking(move || controller.control(p))
            .await
            .map_err(error)??;
        if refresh {
            self.refresh.notify_one();
        }
        Ok(())
    }

    pub async fn control(&self, mut p: MusicControlPayload) -> ApiResult<()> {
        let invalid = |msg| ApiError::new(ErrorCode::InvalidArgument, msg);
        if p.action == MusicAction::ToggleLike {
            // Serialize toggles separately so the network cannot delay transport controls.
            let _serial = self.like_writes.lock().await;
            let current = self.state.snapshot().music;
            let id = p
                .song_id
                .or(current.song_id)
                .filter(|&id| id != 0)
                .ok_or_else(|| invalid("toggle_like requires songId or a current song"))?;
            let want = p.liked.unwrap_or(!current.liked.unwrap_or(false));
            if let Some(client) = &self.client {
                client.set(id, want).await?;
            } else {
                let _transport = self.commands.lock().await;
                p.song_id = Some(id);
                p.liked = Some(want);
                self.dispatch(p).await?;
            }
            let mut controls = self.controls.lock().expect("music controls");
            controls.likes.record(id, Some(want));
            let mut music = self.state.snapshot().music;
            if music.song_id == Some(id) {
                music.liked = Some(want);
                self.publish_change(music);
            }
            return Ok(());
        }
        // Keep play / seek / resume together if another command arrives during a restart.
        let _serial = self.commands.lock().await;
        if p.action == MusicAction::SetPlayMode {
            let mode = p
                .play_mode
                .ok_or_else(|| invalid("set_play_mode requires playMode"))?;
            let previous = {
                let mut controls = self.controls.lock().expect("music controls");
                let mut music = self.state.snapshot().music;
                let previous = music.play_mode.replace(mode);
                controls.pending_mode = Some((mode, std::time::Instant::now()));
                self.publish_change(music);
                previous
            };
            let result = self.dispatch(p).await;
            if result.is_err() {
                let mut controls = self.controls.lock().expect("music controls");
                if controls.pending_mode.take().is_some() {
                    let mut music = self.state.snapshot().music;
                    music.play_mode = previous;
                    self.publish_change(music);
                }
            }
            return result;
        }
        if p.action == MusicAction::PlayTrack && p.song_id.unwrap_or_default() == 0 {
            return Err(invalid("play_track requires songId"));
        }
        if p.action == MusicAction::Seek {
            let Some(pos) = p.position_ms else {
                return Err(ApiError::new(
                    ErrorCode::InvalidArgument,
                    "seek requires positionMs",
                ));
            };
            let ts = now();
            let position = i64::try_from(pos).map_err(|_| {
                ApiError::new(ErrorCode::InvalidArgument, "positionMs out of range")
            })?;
            self.elog.lock().expect("elog lock").note_seek(position, ts);
            self.clock
                .lock()
                .expect("music clock lock")
                .seek(position, ts);
            let _controls = self.controls.lock().expect("music controls");
            let mut cur = self.state.snapshot().music;
            cur.position_ms = position;
            cur.server_timestamp_ms = ts;
            let event = cur
                .track_key
                .as_ref()
                .map(|track| DomainEvent::MusicProgressUpdated {
                    track_key: track.clone(),
                    position_ms: cur.position_ms,
                    duration_ms: cur.duration_ms,
                    playback_rate: cur.playback_rate,
                    server_timestamp_ms: ts,
                });
            self.state.set_music(cur, event);
        }
        self.dispatch(p).await
    }
    pub async fn run(self) {
        use tokio::time::{Duration, Instant, sleep_until};
        let mut next_poll = Instant::now();
        let mut fast_until = next_poll;
        let mut previous = MusicState::default();
        let mut timeline = TrackTimeline::default();
        let mut covers = cover::Monitor::default();
        let mut resolution_attempt = None;
        let mut resolution_task: Option<tokio::task::JoinHandle<Option<(u64, i64)>>> = None;
        let mut lyrics_attempt = None;
        let mut lyrics_task: Option<tokio::task::JoinHandle<Option<MusicLyrics>>> = None;
        let mut like_task: Option<(u64, u64, tokio::task::JoinHandle<Option<bool>>)> = None;
        #[cfg(windows)]
        let watcher = smtc::Watcher::new();
        #[cfg(windows)]
        let changed = &watcher.changed;
        #[cfg(not(windows))]
        let changed = tokio::sync::Notify::new();
        loop {
            tokio::select! {
                _ = sleep_until(next_poll) => {},
                _ = changed.notified() => {},
                _ = self.refresh.notified() => { fast_until = Instant::now() + FAST_WINDOW; }
            }
            let started = Instant::now();
            #[cfg(windows)]
            let (sampled, queue, log) = {
                let skip_key = covers.skip_key();
                let playlist = self.playlist.clone();
                let watcher = self.elog.clone();
                tokio::task::spawn_blocking(move || {
                    let sample = smtc::sample(skip_key.as_deref())
                        .ok()
                        .filter(|(music, _)| !music.title.trim().is_empty());
                    let started = if sample.is_none() {
                        orpheus::player_started_ms()
                    } else {
                        None
                    };
                    let log = {
                        let mut watcher = watcher.lock().expect("elog lock");
                        watcher.poll().ok().flatten().filter(|_| {
                            sample.is_some()
                                || started.is_some_and(|ms| watcher.belongs_to_player(ms))
                        })
                    };
                    let queue = (sample.is_some() || log.is_some())
                        .then(|| playlist.read())
                        .flatten();
                    let sample = sample.or_else(|| {
                        started.map(|_| {
                            (
                                local_player(
                                    log.as_ref(),
                                    queue.as_deref().map_or(&[], Vec::as_slice),
                                ),
                                None,
                            )
                        })
                    });
                    (sample, queue, log)
                })
                .await
                .unwrap_or_default()
            };
            #[cfg(not(windows))]
            let sampled: Option<(MusicState, Option<cover::Image>)> = None;
            #[cfg(not(windows))]
            let queue: Option<Arc<Vec<MusicPlaylistTrack>>> = None;
            #[cfg(not(windows))]
            let log: Option<elog::ElogSnapshot> = None;
            let (mut current, cover) = sampled.unwrap_or((
                MusicState {
                    server_timestamp_ms: now(),
                    ..MusicState::default()
                },
                None,
            ));
            if previous.track_key != current.track_key {
                fast_until = Instant::now() + FAST_WINDOW;
                timeline = TrackTimeline {
                    previous_id: if previous.connected
                        && current.connected
                        && (previous.title != current.title || previous.artist != current.artist)
                    {
                        previous.song_id.or(timeline.previous_id)
                    } else {
                        None
                    },
                    ..Default::default()
                };
                resolution_attempt = None;
                lyrics_attempt = None;
                if let Some(task) = resolution_task.take() {
                    task.abort();
                }
                if let Some(task) = lyrics_task.take() {
                    task.abort();
                }
            }
            next_poll =
                started + Duration::from_millis(if started < fast_until { 200 } else { 500 });
            current.playlist_count = queue.as_ref().map(|q| q.len() as u32);
            apply_player_controls(&mut current, log.as_ref());
            let authoritative = timeline.apply_local(
                &mut current,
                queue.as_deref().map_or(&[], Vec::as_slice),
                log.as_ref(),
            );
            if let Some(snapshot) = authoritative {
                if current.artist.is_empty() {
                    current.artist = snapshot.artist.clone();
                }
                if current.album.is_empty() {
                    current.album = snapshot.album.clone();
                }
                current.position_ms = snapshot.position_ms;
                current.playback_state = if snapshot.ended {
                    PlaybackState::Stopped
                } else if snapshot.pausing {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                };
                current.playback_rate = if snapshot.pausing || snapshot.ended {
                    0.0
                } else {
                    1.0
                };
            }
            if let Some(key) = current.track_key.clone() {
                // Resolve metadata independently of downloading and caching lyrics.
                // A local ID arriving during a search always takes precedence.
                if resolution_task.as_ref().is_some_and(|t| t.is_finished())
                    && let Some(task) = resolution_task.take()
                    && let Ok(Some(result)) = task.await
                {
                    timeline.resolved = Some(result);
                    current.song_id = timeline.song_id();
                }
                let id = current.song_id;
                if (id.is_none() || timeline.duration(0) == 0) && resolution_attempt != Some(id) {
                    if let Some(task) = resolution_task.take() {
                        task.abort();
                    }
                    resolution_attempt = Some(id);
                    let lyrics = self.lyrics.clone();
                    let title = current.title.clone();
                    let artist = current.artist.clone();
                    resolution_task = Some(tokio::spawn(async move {
                        match id {
                            Some(id) => lyrics.song_duration(id).await,
                            None => lyrics.search_song_id(&title, &artist).await,
                        }
                    }));
                }
                current.duration_ms = timeline.duration(current.duration_ms);
                if previous.track_key == current.track_key && previous.song_id == id {
                    current.lyrics = previous.lyrics.clone();
                }
                if lyrics_attempt != id {
                    if let Some(task) = lyrics_task.take() {
                        task.abort();
                    }
                    lyrics_attempt = id;
                    if let Some(id) = id {
                        let lyrics = self.lyrics.clone();
                        lyrics_task =
                            Some(tokio::spawn(async move { lyrics.get(&key, id).await.ok() }));
                    }
                }
                if lyrics_task.as_ref().is_some_and(|task| task.is_finished())
                    && let Some(task) = lyrics_task.take()
                {
                    current.lyrics = task.await.ok().flatten();
                }
            }
            covers
                .update(&self.state, &self.playlist, &mut current, cover)
                .await;
            let completed = if like_task
                .as_ref()
                .is_some_and(|(id, _, task)| Some(*id) != current.song_id || task.is_finished())
            {
                let (id, revision, task) = like_task.take().expect("pending like query");
                if Some(id) == current.song_id {
                    Some((id, revision, task.await.ok().flatten()))
                } else {
                    task.abort();
                    None
                }
            } else {
                None
            };
            let mut controls = self.controls.lock().expect("music controls");
            if let Some(id) = current.song_id {
                controls.likes.observe(id, current.liked);
                if let Some((id, revision, liked)) = completed {
                    controls.likes.complete(id, revision, liked);
                }
                let (liked, query) = controls.likes.lookup(id);
                current.liked = liked;
                if let (Some(revision), Some(client), None) =
                    (query, self.client.clone(), &like_task)
                {
                    like_task = Some((
                        id,
                        revision,
                        tokio::spawn(async move { client.get(id).await }),
                    ));
                }
            }
            if let Some((mode, since)) = controls.pending_mode {
                if !current.connected
                    || current.play_mode == Some(mode)
                    || since.elapsed().as_millis() >= 2500
                {
                    controls.pending_mode = None;
                } else {
                    current.play_mode = Some(mode);
                }
            }
            let ts = current.server_timestamp_ms;
            let mut clock = self.clock.lock().expect("music clock lock");
            let tracked_pos = if authoritative.is_some() {
                clock.sync_authoritative(current.track_key.as_deref(), current.position_ms, ts)
            } else {
                clock.sync(
                    current.track_key.as_deref(),
                    current.position_ms,
                    current.duration_ms,
                    current.playback_state,
                    ts,
                )
            };
            current.position_ms = tracked_pos;
            let event = music_event(&previous, &current);
            self.state.set_music(current.clone(), event);
            previous = current;
        }
    }
}
// Without SMTC, only an event from the running player can identify the song.
// A running process or a cached playlist alone is not a playback session.
#[cfg(any(windows, test))]
fn local_player(log: Option<&elog::ElogSnapshot>, queue: &[MusicPlaylistTrack]) -> MusicState {
    let mut music = MusicState {
        source_app: Some("cloudmusic.exe (local)".into()),
        server_timestamp_ms: now(),
        ..Default::default()
    };
    let Some(log) = log.filter(|s| !s.ended && (s.song_id.is_some() || !s.title.trim().is_empty()))
    else {
        return music;
    };
    let entry = log
        .song_id
        .and_then(|id| queue.iter().find(|track| track.song_id == id));
    music.connected = true;
    music.song_id = log.song_id;
    music.title = entry.map_or(&log.title, |t| &t.title).clone();
    music.artist = entry.map_or(&log.artist, |t| &t.artist).clone();
    music.album = entry.map_or(&log.album, |t| &t.album).clone();
    let identity = match log.song_id {
        Some(id) => format!("netease:{id}"),
        None => format!("{}\0{}\0{}", music.title, music.artist, music.album),
    };
    music.track_key = Some(hex::encode(Sha256::digest(identity)));
    music
}

fn apply_player_controls(current: &mut MusicState, snapshot: Option<&elog::ElogSnapshot>) {
    // The tray and playback mode remain live while the track metadata catches up.
    if current.connected
        && let Some(snapshot) = snapshot
    {
        current.play_mode = snapshot.play_mode;
        current.liked = snapshot.liked;
    }
}

fn elog_matches(current: &MusicState, snapshot: &elog::ElogSnapshot) -> bool {
    if !current.connected {
        return false;
    }
    if let Some(id) = current.song_id {
        return snapshot.song_id == Some(id);
    }
    if snapshot.title.is_empty()
        && snapshot.song_id.is_some()
        && current
            .source_app
            .as_deref()
            .is_some_and(|app| app.to_ascii_lowercase().contains("cloudmusic"))
    {
        return true;
    }
    let title = playlist::normalized(&current.title);
    let logged = playlist::normalized(&snapshot.title);
    !title.is_empty()
        && !logged.is_empty()
        && (title == logged
            || (title.chars().count().min(logged.chars().count()) >= 3
                && (title.contains(&logged) || logged.contains(&title))))
}
#[cfg(windows)]
mod smtc {
    use super::*;
    use windows::{
        Foundation::{EventRegistrationToken, TypedEventHandler},
        Media::Control::{
            GlobalSystemMediaTransportControlsSession as Session,
            GlobalSystemMediaTransportControlsSessionManager as Manager,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        },
        Storage::Streams::DataReader,
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    };
    struct Apartment;
    impl Apartment {
        fn enter() -> ApiResult<Self> {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(error)?;
            Ok(Self)
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { RoUninitialize() }
        }
    }
    pub struct Watcher {
        pub changed: std::sync::Arc<tokio::sync::Notify>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    struct SessionEvents {
        session: Session,
        media: Option<EventRegistrationToken>,
        playback: Option<EventRegistrationToken>,
        timeline: Option<EventRegistrationToken>,
    }
    impl Drop for SessionEvents {
        fn drop(&mut self) {
            if let Some(token) = self.media {
                let _ = self.session.RemoveMediaPropertiesChanged(token);
            }
            if let Some(token) = self.playback {
                let _ = self.session.RemovePlaybackInfoChanged(token);
            }
            if let Some(token) = self.timeline {
                let _ = self.session.RemoveTimelinePropertiesChanged(token);
            }
        }
    }
    impl Watcher {
        pub fn new() -> Self {
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };
            let changed = Arc::new(tokio::sync::Notify::new());
            let stop = Arc::new(AtomicBool::new(false));
            let signal = changed.clone();
            let cancelled = stop.clone();
            std::thread::spawn(move || {
                let Ok(_apartment) = Apartment::enter() else {
                    return;
                };
                let Ok(manager) = Manager::RequestAsync().and_then(|op| op.get()) else {
                    return;
                };
                let refresh = Arc::new(AtomicBool::new(true));
                let refresh_signal = refresh.clone();
                let manager_signal = signal.clone();
                let token = manager
                    .SessionsChanged(&TypedEventHandler::new(move |_, _| {
                        refresh_signal.store(true, Ordering::Release);
                        manager_signal.notify_one();
                        Ok(())
                    }))
                    .ok();
                let mut subscriptions = None;
                while !cancelled.load(Ordering::Acquire) {
                    if refresh.swap(false, Ordering::AcqRel) {
                        subscriptions = None;
                        if let Ok(session) = session() {
                            let media_signal = signal.clone();
                            let media = session
                                .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                    media_signal.notify_one();
                                    Ok(())
                                }))
                                .ok();
                            let playback_signal = signal.clone();
                            let playback = session
                                .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                                    playback_signal.notify_one();
                                    Ok(())
                                }))
                                .ok();
                            let timeline_signal = signal.clone();
                            let timeline = session
                                .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                    timeline_signal.notify_one();
                                    Ok(())
                                }))
                                .ok();
                            subscriptions = Some(SessionEvents {
                                session,
                                media,
                                playback,
                                timeline,
                            });
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                drop(subscriptions);
                if let Some(token) = token {
                    let _ = manager.RemoveSessionsChanged(token);
                }
            });
            Self { changed, stop }
        }
    }
    impl Drop for Watcher {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    fn session() -> ApiResult<Session> {
        let manager = Manager::RequestAsync()
            .map_err(error)?
            .get()
            .map_err(error)?;
        let sessions = manager.GetSessions().map_err(error)?;
        for s in sessions {
            let Ok(app_id) = s.SourceAppUserModelId() else {
                continue;
            };
            let name = app_id.to_string().to_lowercase();
            if name.contains("cloudmusic")
                || name.contains("netease")
                || name.contains("网易云音乐")
            {
                return Ok(s);
            }
        }
        Err(error("NetEase CloudMusic SMTC session not found"))
    }
    pub fn control(
        p: MusicControlPayload,
        fallback: impl FnOnce() -> ApiResult<()>,
    ) -> ApiResult<()> {
        let Ok(_apartment) = Apartment::enter() else {
            return fallback();
        };
        let Ok(session) = session() else {
            return fallback();
        };
        let operation = match p.action {
            MusicAction::SetPlayMode | MusicAction::ToggleLike | MusicAction::PlayTrack => {
                return Err(error("Not an SMTC action"));
            }
            MusicAction::Play => session.TryPlayAsync(),
            MusicAction::Pause => session.TryPauseAsync(),
            MusicAction::Toggle => session.TryTogglePlayPauseAsync(),
            MusicAction::Next => session.TrySkipNextAsync(),
            MusicAction::Previous => session.TrySkipPreviousAsync(),
            MusicAction::Seek => {
                let can_seek = session
                    .GetPlaybackInfo()
                    .and_then(|p| p.Controls())
                    .and_then(|c| c.IsPlaybackPositionEnabled())
                    .unwrap_or(false);
                if !can_seek {
                    return fallback();
                }
                let pos = p
                    .position_ms
                    .and_then(|p| p.checked_mul(10000))
                    .and_then(|p| i64::try_from(p).ok())
                    .ok_or_else(|| {
                        ApiError::new(ErrorCode::InvalidArgument, "positionMs out of range")
                    })?;
                session.TryChangePlaybackPositionAsync(pos)
            }
        };
        let Ok(operation) = operation else {
            return fallback();
        };
        // Do not replay an ambiguous completion: Next/Previous could skip twice.
        if operation.get().map_err(error)? {
            Ok(())
        } else {
            fallback()
        }
    }
    type Sample = (MusicState, Option<cover::Image>);
    pub fn sample(skip_thumbnail_for: Option<&str>) -> ApiResult<Sample> {
        let _apartment = Apartment::enter()?;
        let session = session()?;
        let props = session
            .TryGetMediaPropertiesAsync()
            .map_err(error)?
            .get()
            .map_err(error)?;
        let title = props.Title().map_err(error)?.to_string();
        let artist = props.Artist().map_err(error)?.to_string();
        let album = props.AlbumTitle().map_err(error)?.to_string();
        let track = hex::encode(Sha256::digest(format!("{title}\0{artist}\0{album}")));
        let playback = session.GetPlaybackInfo().map_err(error)?;
        let state = match playback.PlaybackStatus().map_err(error)? {
            Status::Playing => PlaybackState::Playing,
            Status::Paused => PlaybackState::Paused,
            _ => PlaybackState::Stopped,
        };
        let timeline = session.GetTimelineProperties().map_err(error)?;
        let start = timeline.StartTime().map_err(error)?.Duration / 10000;
        let duration = (timeline.EndTime().map_err(error)?.Duration / 10000 - start).max(0);
        let rate = if state == PlaybackState::Playing {
            playback
                .PlaybackRate()
                .and_then(|r| r.Value())
                .unwrap_or(1.0)
        } else {
            0.0
        };
        let stamp = now();
        let updated =
            timeline.LastUpdatedTime().map_err(error)?.UniversalTime / 10000 - 11644473600000;
        // EndTime may be zero or still belong to the previous song. Clamp
        // only after the sampler has selected the best available duration.
        let elapsed = if updated > 0 {
            (stamp - updated).max(0)
        } else {
            0
        };
        let position = (timeline.Position().map_err(error)?.Duration / 10000 - start)
            .saturating_add((elapsed as f64 * rate) as i64)
            .max(0);
        let cover = (|| {
            if skip_thumbnail_for == Some(track.as_str()) {
                return None;
            }
            let stream = props.Thumbnail().ok()?.OpenReadAsync().ok()?.get().ok()?;
            let size = stream.Size().ok()?;
            if size == 0 || size > 8 * 1024 * 1024 {
                return None;
            }
            let mime = stream.ContentType().ok()?.to_string();
            if !mime.starts_with("image/") {
                return None;
            }
            let reader = DataReader::CreateDataReader(&stream).ok()?;
            let loaded = reader.LoadAsync(size as u32).ok()?.get().ok()?;
            if u64::from(loaded) != size {
                return None;
            }
            let mut bytes = vec![0; loaded as usize];
            reader.ReadBytes(&mut bytes).ok()?;
            Some(cover::Image::new(mime, bytes))
        })();
        Ok((
            MusicState {
                connected: true,
                source_app: Some(session.SourceAppUserModelId().map_err(error)?.to_string()),
                track_key: Some(track),
                song_id: None,
                playlist_count: None,
                liked: None,
                play_mode: None,
                title,
                artist,
                album,
                cover_url: None,
                playback_state: state,
                duration_ms: duration,
                position_ms: position,
                playback_rate: rate,
                server_timestamp_ms: stamp,
                lyrics: None,
            },
            cover,
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authoritative_clock_accepts_forward_backward_zero_and_paused_positions() {
        let mut clock = PlaybackClock::default();
        for (position, time) in [
            (10000, 1000),
            (50000, 2000),
            (2000, 3000),
            (0, 4000),
            (0, 4500),
        ] {
            assert_eq!(
                clock.sync_authoritative(Some("track"), position, time),
                position
            );
        }
        assert_eq!(
            clock.sync(Some("track"), 0, 60000, PlaybackState::Paused, 5000),
            0
        );
        assert_eq!(
            clock.sync(Some("track"), 0, 60000, PlaybackState::Playing, 5500),
            500
        );
        assert_eq!(clock.sync_authoritative(Some("next"), 0, 6000), 0);
        clock.seek(30000, 7000);
        assert_eq!(clock.sync_authoritative(Some("next"), 0, 6500), 30000);
        assert_eq!(clock.sync_authoritative(Some("next"), 42, 7000), 42);
        assert_eq!(clock.sync_authoritative(Some("next"), 0, 7000), 0);
    }

    #[test]
    fn switch_discards_moving_stale_timeline_then_accepts_zero() {
        let mut clock = PlaybackClock::default();
        let mut sample =
            |track: &str, pos, ts| clock.sync(Some(track), pos, 240000, PlaybackState::Playing, ts);
        assert_eq!(sample("A", 135000, 1000), 135000);
        assert_eq!(sample("B", 135200, 1200), 0);
        assert_eq!(sample("B", 135400, 1400), 200);
        assert_eq!(sample("B", 135400, 1600), 400);
        assert_eq!(sample("B", 0, 1800), 0);
        assert_eq!(sample("B", 0, 2000), 200);
        assert_eq!(sample("B", 450, 2200), 450);
        assert_eq!(sample("B", 0, 2400), 0);
        assert_eq!(sample("C", 67000, 2600), 67000);
        assert_eq!(sample("C", 0, 8000), 0);
        assert_eq!(sample("C", 0, 8200), 200);
    }

    #[test]
    fn rapid_skips_still_reject_the_first_songs_position() {
        let mut clock = PlaybackClock::default();
        clock.sync_authoritative(Some("A"), 135000, 1000);
        for (key, pos, ts) in [("B", 135200, 1200), ("C", 135400, 1400)] {
            assert_eq!(
                clock.sync(Some(key), pos, 200000, PlaybackState::Playing, ts),
                0
            );
        }
        assert_eq!(
            clock.sync(Some("C"), 130, 200000, PlaybackState::Playing, 1600),
            130
        );
    }

    #[test]
    fn matching_log_immediately_replaces_stale_switch_estimate() {
        let mut clock = PlaybackClock::default();
        clock.sync_authoritative(Some("A"), 135000, 1000);
        assert_eq!(
            clock.sync(Some("B"), 138000, 200000, PlaybackState::Playing, 1200),
            0
        );
        assert_eq!(clock.sync_authoritative(Some("B"), 9000, 1200), 9000);
        assert_eq!(
            clock.sync(Some("B"), 0, 200000, PlaybackState::Paused, 1400),
            0
        );
    }

    #[test]
    fn duration_priority_is_per_song_and_survives_late_or_missing_samples() {
        let sample = || MusicState {
            connected: true,
            source_app: Some("cloudmusic.exe".into()),
            title: "Song B".into(),
            artist: "One & Two".into(),
            duration_ms: 135000,
            ..Default::default()
        };
        let queue = [MusicPlaylistTrack {
            song_id: 2,
            title: "song b".into(),
            artist: "One / Two".into(),
            album: "Album".into(),
            cover_url: None,
            source_name: None,
            display_order: 0,
            duration_ms: 240000,
        }];
        let mut log = elog::ElogSnapshot {
            song_id: Some(1),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 135000,
            position_ms: 128000,
            liked: None,
            play_mode: None,
            ended: false,
            pausing: false,
        };
        let mut timeline = TrackTimeline {
            previous_id: Some(1),
            ..Default::default()
        };
        let mut current = sample();
        assert!(
            timeline
                .apply_local(&mut current, &[], Some(&log))
                .is_none()
        );
        assert_eq!(current.song_id, None);
        assert_eq!(timeline.duration(current.duration_ms), 135000);
        timeline.resolved = Some((2, 239500));
        assert_eq!(timeline.duration(current.duration_ms), 239500);
        assert!(
            timeline
                .apply_local(&mut current, &queue, Some(&log))
                .is_none()
        );
        assert_eq!(current.song_id, Some(2));
        assert_eq!(timeline.duration(current.duration_ms), 240000);
        log.song_id = Some(2);
        log.duration_ms = 240123;
        assert!(
            timeline
                .apply_local(&mut sample(), &queue, Some(&log))
                .is_some()
        );
        assert_eq!(timeline.duration(current.duration_ms), 240123);
        timeline.apply_local(&mut sample(), &[], None);
        assert_eq!(timeline.duration(135000), 240123);
        assert_eq!(TrackTimeline::default().duration(0), 0);

        // Log has only an ID and SMTC omitted the artist. The queue can
        // still supply a duration, even if a late search chose another song.
        log.duration_ms = 0;
        let mut timeline = TrackTimeline::default();
        let mut current = sample();
        current.artist.clear();
        assert!(
            timeline
                .apply_local(&mut current, &queue, Some(&log))
                .is_some()
        );
        assert_eq!(current.song_id, Some(2));
        timeline.resolved = Some((3, 333000));
        assert_eq!(timeline.duration(135000), 240000);
        assert_eq!(timeline.song_id(), Some(2));
        timeline.playlist_ms = 0;
        assert_eq!(timeline.duration(135000), 135000);
    }

    #[test]
    fn duration_and_progress_corrections_publish_immediately() {
        let old = MusicState {
            track_key: Some("B".into()),
            duration_ms: 135000,
            position_ms: 5100,
            playback_state: PlaybackState::Playing,
            playback_rate: 1.0,
            server_timestamp_ms: 1000,
            ..Default::default()
        };
        let mut sampled = MusicState {
            duration_ms: 240000,
            server_timestamp_ms: 1200,
            position_ms: 5300,
            ..old.clone()
        };
        assert!(
            matches!(music_event(&old,&sampled),Some(DomainEvent::MusicChanged{music}) if music.duration_ms==240000)
        );
        sampled.duration_ms = old.duration_ms;
        sampled.position_ms = 4900;
        assert!(music_event(&old, &sampled).is_none());
        sampled.position_ms = 4899;
        assert!(matches!(
            music_event(&old, &sampled),
            Some(DomainEvent::MusicProgressUpdated {
                position_ms: 4899,
                ..
            })
        ));
        sampled.position_ms = 0;
        assert!(matches!(
            music_event(&old, &sampled),
            Some(DomainEvent::MusicProgressUpdated { position_ms: 0, .. })
        ));
    }

    #[tokio::test]
    async fn transport_commands_wake_the_sampler() {
        struct Accept;
        impl MediaController for Accept {
            fn control(&self, _: MusicControlPayload) -> ApiResult<()> {
                Ok(())
            }
        }
        let service = MusicService::with_controller(
            StateStore::new("test".into()),
            Storage::open(":memory:").await.unwrap(),
            Arc::new(Accept),
        );
        for action in [
            MusicAction::Play,
            MusicAction::Pause,
            MusicAction::Toggle,
            MusicAction::Next,
            MusicAction::Previous,
            MusicAction::PlayTrack,
        ] {
            service
                .control(MusicControlPayload {
                    action,
                    song_id: Some(42),
                    liked: None,
                    play_mode: None,
                    position_ms: None,
                })
                .await
                .unwrap();
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                service.refresh.notified(),
            )
            .await
            .expect("missing fast refresh");
        }
    }

    #[test]
    fn tray_heart_survives_metadata_lag_and_respects_song_verdicts() {
        let mut current = MusicState {
            connected: true,
            song_id: Some(1),
            ..Default::default()
        };
        let mut snapshot = elog::ElogSnapshot {
            liked: Some(true),
            play_mode: None,
            song_id: Some(1),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 0,
            position_ms: 0,
            pausing: false,
            ended: false,
        };
        let mut cache = netease::Cache::default();
        apply_player_controls(&mut current, Some(&snapshot));
        assert_eq!(current.liked, Some(true));
        cache.observe(1, current.liked);
        current.song_id = Some(2);
        current.liked = None;
        assert!(!elog_matches(&current, &snapshot));
        apply_player_controls(&mut current, Some(&snapshot));
        cache.observe(2, current.liked);
        assert_eq!(cache.lookup(2).0, Some(true));
        snapshot.song_id = Some(2);
        snapshot.liked = Some(false);
        apply_player_controls(&mut current, Some(&snapshot));
        cache.observe(2, current.liked);
        assert_eq!(cache.lookup(2).0, Some(false));
        cache.record(2, Some(true));
        cache.observe(2, current.liked);
        assert_eq!(cache.lookup(2).0, Some(true));
        cache.observe(1, Some(false));
        cache.observe(2, Some(false));
        assert_eq!(cache.lookup(2).0, Some(true));
    }

    #[test]
    fn cover_arrival_and_version_change_publish_music_changed() {
        let mut previous = MusicState {
            track_key: Some("track".into()),
            ..Default::default()
        };
        for version in ["0000000000000001", "0000000000000002"] {
            let mut current = previous.clone();
            current.cover_url = Some(format!("/api/v1/music/cover/track?v={version}"));
            assert!(
                matches!(music_event(&previous,&current),Some(DomainEvent::MusicChanged { music }) if music.cover_url==current.cover_url)
            );
            assert!(music_event(&current, &current).is_none());
            previous = current;
        }
    }

    #[test]
    fn local_player_requires_live_track_and_matches_queue_by_id() {
        let queue = [MusicPlaylistTrack {
            song_id: 42,
            title: "歌曲".into(),
            artist: "歌手".into(),
            album: "专辑".into(),
            cover_url: None,
            source_name: None,
            display_order: 0,
            duration_ms: 180000,
        }];
        let idle = local_player(None, &queue);
        assert!(!idle.connected && idle.track_key.is_none() && idle.source_app.is_some());
        let mut log = elog::ElogSnapshot {
            song_id: Some(42),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 0,
            position_ms: 3500,
            liked: None,
            play_mode: None,
            ended: false,
            pausing: true,
        };
        let mut current = local_player(Some(&log), &queue);
        assert!(current.connected);
        assert_eq!(current.title, "歌曲");
        let mut timeline = TrackTimeline::default();
        assert!(
            timeline
                .apply_local(&mut current, &queue, Some(&log))
                .is_some()
        );
        assert_eq!(timeline.duration(0), 180000);
        log.ended = true;
        assert!(!local_player(Some(&log), &queue).connected);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a running CloudMusic client with a playing or paused track"]
    fn installed_player_has_live_track() {
        let started = orpheus::player_started_ms().expect("CloudMusic process");
        let mut watcher = elog::ElogWatcher::open_default();
        let log = watcher.poll().unwrap().expect("playback event");
        assert!(watcher.belongs_to_player(started));
        let queue = playlist::Playlist::local().read().unwrap_or_default();
        let current = local_player(Some(&log), &queue);
        assert!(current.connected && !current.title.is_empty());
    }

    #[test]
    fn elog_matching_requires_connected_track_and_rejects_conflicting_id() {
        let mut current = MusicState {
            connected: true,
            title: "Example Song (Live)".into(),
            ..Default::default()
        };
        let mut snapshot = elog::ElogSnapshot {
            liked: None,
            play_mode: None,
            song_id: Some(42),
            title: "example song".into(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 100000,
            position_ms: 0,
            pausing: false,
            ended: false,
        };
        assert!(elog_matches(&current, &snapshot));
        current.song_id = Some(43);
        assert!(!elog_matches(&current, &snapshot));
        current.song_id = Some(42);
        snapshot.title = "different".into();
        assert!(elog_matches(&current, &snapshot));
        current.connected = false;
        assert!(!elog_matches(&current, &snapshot));
        current.connected = true;
        current.song_id = None;
        snapshot.title.clear();
        assert!(!elog_matches(&current, &snapshot));
    }

    struct RejectControl;
    #[test]
    fn shortcut_only_toggles_current_track_when_needed() {
        let mut current = MusicState {
            song_id: Some(17),
            liked: Some(true),
            ..Default::default()
        };
        let mut payload = MusicControlPayload {
            action: MusicAction::ToggleLike,
            song_id: Some(17),
            liked: Some(true),
            position_ms: None,
            play_mode: None,
        };
        assert!(!should_send_like_shortcut(&current, &payload).unwrap());
        payload.liked = Some(false);
        assert!(should_send_like_shortcut(&current, &payload).unwrap());
        current.liked = Some(false);
        assert!(!should_send_like_shortcut(&current, &payload).unwrap());
        current.liked = None;
        assert!(should_send_like_shortcut(&current, &payload).unwrap());
        current.song_id = Some(18);
        assert_eq!(
            should_send_like_shortcut(&current, &payload)
                .unwrap_err()
                .message,
            netease::login_error().message
        );
        current.song_id = None;
        assert!(should_send_like_shortcut(&current, &payload).is_err());
        payload.song_id = None;
        assert!(should_send_like_shortcut(&current, &payload).is_err());
    }
    impl MediaController for RejectControl {
        fn control(&self, _: MusicControlPayload) -> ApiResult<()> {
            Err(error("test controller rejected seek"))
        }
    }
    #[tokio::test]
    async fn failed_mode_restores_state_and_failed_like_never_publishes() {
        let state = StateStore::new("test".into());
        let storage = Storage::open(":memory:").await.unwrap();
        state.set_music(
            MusicState {
                song_id: Some(42),
                play_mode: Some(MusicPlayMode::Order),
                ..Default::default()
            },
            None,
        );
        let service =
            MusicService::with_controller(state.clone(), storage, Arc::new(RejectControl));
        let mut events = state.events.subscribe();
        let mode =
            serde_json::from_str(r#"{"action":"set_play_mode","playMode":"shuffle"}"#).unwrap();
        assert!(service.control(mode).await.is_err());
        for expected in [MusicPlayMode::Shuffle, MusicPlayMode::Order] {
            assert!(
                matches!(events.try_recv().unwrap().event,DomainEvent::MusicChanged {music} if music.play_mode==Some(expected))
            );
        }
        let like = serde_json::from_str(r#"{"action":"toggle_like"}"#).unwrap();
        assert!(service.control(like).await.is_err());
        assert!(events.try_recv().is_err());
        assert_eq!(state.snapshot().music.liked, None);
    }

    #[test]
    fn music_extensions_publish_full_events() {
        let old = MusicState::default();
        for new in [
            MusicState {
                liked: Some(false),
                ..Default::default()
            },
            MusicState {
                play_mode: Some(MusicPlayMode::Shuffle),
                ..Default::default()
            },
            MusicState {
                playlist_count: Some(0),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                music_event(&old, &new),
                Some(DomainEvent::MusicChanged { .. })
            ));
            assert!(matches!(
                music_event(&new, &old),
                Some(DomainEvent::MusicChanged { .. })
            ));
            assert!(music_event(&new, &new).is_none());
        }
    }
    #[tokio::test]
    async fn seek_publishes_immediately_and_propagates_controller_failure() {
        let storage = Storage::open(":memory:").await.unwrap();
        let state = StateStore::new("test".into());
        state.set_music(
            MusicState {
                track_key: Some("test-track".into()),
                duration_ms: 100000,
                ..Default::default()
            },
            None,
        );
        let service = MusicService::with_controller(
            state.clone(),
            storage,
            std::sync::Arc::new(RejectControl),
        );
        assert!(service.elog.lock().unwrap().snapshot(now()).is_none());
        let mut events = state.events.subscribe();
        let result = service
            .control(MusicControlPayload {
                action: MusicAction::Seek,
                position_ms: Some(42500),
                liked: None,
                play_mode: None,
                song_id: None,
            })
            .await;
        assert_eq!(result.unwrap_err().message, "test controller rejected seek");
        assert_eq!(state.snapshot().music.position_ms, 42500);
        assert_eq!(service.clock.lock().unwrap().estimated_pos_ms, 42500);
        let event = events.try_recv().unwrap();
        assert!(matches!(
            event.event,
            DomainEvent::MusicProgressUpdated {
                position_ms: 42500,
                ..
            }
        ));
        assert!(
            service
                .control(MusicControlPayload {
                    action: MusicAction::Seek,
                    position_ms: None,
                    liked: None,
                    play_mode: None,
                    song_id: None,
                })
                .await
                .is_err()
        );
        assert!(
            service
                .control(MusicControlPayload {
                    action: MusicAction::Seek,
                    position_ms: Some(u64::MAX),
                    liked: None,
                    play_mode: None,
                    song_id: None,
                })
                .await
                .is_err()
        );
    }
    #[test]
    fn lrc_offsets_multiple_timestamps_and_translation() {
        let l = parse_lrc("[offset:10]\n[00:01.25][00:02.500]hello\n[00:03]world");
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].start_ms, 1260);
        assert_eq!(l[1].text, "hello");
        assert_eq!(l[0].end_ms, Some(2510));
        let m = parse_lyrics("t", "[00:01]hello", "", "[00:01]你好");
        assert!(m.has_translation);
    }
    #[test]
    fn yrc_unicode_words() {
        let m = parse_lyrics(
            "t",
            "",
            "[1000,600](1000,200,0)你(1200,400,0)好",
            "[00:01]Hello",
        );
        assert_eq!(m.lines[0].text, "你好");
        assert_eq!(m.lines[0].words.as_ref().unwrap()[1].end_ms, 1600);
        assert!(m.has_translation && m.has_word_timings);
    }
    #[test]
    fn yrc_prefers_its_own_translation_and_romanization_timeline() {
        let translated = "[00:15.240]第一句\n[00:18.940]第二句";
        let lyrics = parse_lyrics_full(
            "t",
            "[00:15.250]LRC",
            SAMPLE_YRC,
            "[00:15.25]普通译文",
            translated,
            "[00:15.25]normal",
            "[00:15.240]first\n[00:18.940]second",
        );
        assert!(lyrics.has_translation && lyrics.has_word_timings);
        assert_eq!(lyrics.raw_translated_lrc.as_deref(), Some(translated));
        assert_eq!(lyrics.lines[0].translated_text.as_deref(), Some("第一句"));
        assert_eq!(lyrics.lines[1].translated_text.as_deref(), Some("第二句"));
        assert_eq!(lyrics.lines[1].romanized_text.as_deref(), Some("second"));
    }

    const SAMPLE_YRC: &str = "[15240,3080](15240,3080,0)A\n[18940,3040](18940,3040,0)B\n[22640,2930](22640,2930,0)C\n[25850,1750](25850,1750,0)D";

    #[test]
    fn ordinary_translation_matches_yrc_with_inclusive_tolerance_and_ignores_blanks() {
        let lyrics = parse_lyrics_full(
            "t",
            "",
            SAMPLE_YRC,
            "[00:15.01]  \n[00:15.25]甲\n[00:19.14]乙\n[00:23.24]丙\n[00:26.451]太远",
            "  ",
            "[00:19.14]second",
            "",
        );
        let texts: Vec<_> = lyrics
            .lines
            .iter()
            .map(|l| l.translated_text.as_deref())
            .collect();
        assert_eq!(texts, [Some("甲"), Some("乙"), Some("丙"), None]);
        assert_eq!(lyrics.lines[1].romanized_text.as_deref(), Some("second"));
        let blank = parse_lyrics(
            "t",
            "",
            SAMPLE_YRC,
            "[00:15.240]   \n[00:18.94]\n[00:23.241]太远",
        );
        assert!(!blank.has_translation);
        assert!(blank.lines.iter().all(|l| l.translated_text.is_none()));
    }

    #[test]
    fn lrc_prefers_normal_fields_and_falls_back_when_absent() {
        let lrc = "[00:15.25]A";
        let lyric = parse_lyrics_full(
            "t",
            lrc,
            "invalid",
            "[00:15.25]甲",
            "[00:15.240]乙",
            "[00:15.25]a",
            "[00:15.240]b",
        );
        assert_eq!(lyric.lines[0].translated_text.as_deref(), Some("甲"));
        assert_eq!(lyric.lines[0].romanized_text.as_deref(), Some("a"));
        let fallback = parse_lyrics_full("t", lrc, "", "", "[00:15.240]乙", "", "[00:15.240]b");
        assert_eq!(fallback.lines[0].translated_text.as_deref(), Some("乙"));
        assert_eq!(fallback.lines[0].romanized_text.as_deref(), Some("b"));
    }

    #[test]
    fn alignment_reserves_exact_then_nearest_pairs_without_reusing_lines() {
        let lyrics = parse_lyrics(
            "t",
            "[00:01]a\n[00:01.4]b\n[00:03]c\n[00:03]d\n[00:05]e\n[00:05.4]f",
            "",
            "[00:01.35]A\n[00:01.4]B\n[00:03]C\n[00:05.35]F",
        );
        let texts: Vec<_> = lyrics
            .lines
            .iter()
            .map(|l| l.translated_text.as_deref())
            .collect();
        assert_eq!(
            texts,
            [Some("A"), Some("B"), Some("C"), None, None, Some("F")]
        );
        let closer = parse_lyrics("t", "[00:01]a", "", "[00:00.6]far\n[00:01.01]near");
        assert_eq!(closer.lines[0].translated_text.as_deref(), Some("near"));
    }

    #[tokio::test]
    async fn stale_translation_realigns_offline_and_persists_in_sqlite() {
        let storage = Storage::open(":memory:").await.unwrap();
        let service = LyricsService::new(storage.clone());
        let mut old = parse_lyrics("t", "", SAMPLE_YRC, "");
        old.raw_translated_lrc = Some("[00:15.25]甲\n[00:19.14]乙".into());
        assert!(!old.has_translation);
        storage.cache_lyrics(old, Some(17), 0).await.unwrap();
        let healed = service
            .get_or_refresh("t", 17, async { Err(error("offline")) })
            .await
            .unwrap();
        assert!(healed.has_translation);
        assert_eq!(healed.lines[1].translated_text.as_deref(), Some("乙"));
        let stored = storage.lyrics("t".into()).await.unwrap().unwrap();
        assert!(stored.has_translation);
        assert_eq!(stored.lines[0].translated_text.as_deref(), Some("甲"));
        let hit = service
            .get_or_refresh("t", 17, async { panic!("already healed") })
            .await
            .unwrap();
        assert_eq!(hit.source, LyricsSource::Cache);
    }

    #[tokio::test]
    async fn legacy_yrc_without_translation_refreshes_once_and_preserves_cached_lyrics() {
        let storage = Storage::open(":memory:").await.unwrap();
        let service = LyricsService::new(storage.clone());
        for track in ["translated", "untranslated"] {
            storage
                .cache_lyrics(parse_lyrics(track, "", SAMPLE_YRC, ""), Some(17), 0)
                .await
                .unwrap();
        }
        let refreshed = service
            .get_or_refresh("translated", 17, async {
                Ok(parse_lyrics_full(
                    "translated",
                    "",
                    SAMPLE_YRC,
                    "",
                    "[00:15.24]新译文",
                    "",
                    "",
                ))
            })
            .await
            .unwrap();
        assert!(refreshed.has_translation);
        assert!(
            storage
                .lyrics("translated".into())
                .await
                .unwrap()
                .unwrap()
                .has_translation
        );
        let offline = service
            .get_or_refresh("untranslated", 17, async { Err(error("offline")) })
            .await
            .unwrap();
        assert_eq!(offline.lines.len(), 4);
        let unchanged = service
            .get_or_refresh("untranslated", 17, async {
                Ok(parse_lyrics_full(
                    "untranslated",
                    "",
                    SAMPLE_YRC,
                    "",
                    "",
                    "",
                    "[00:15.24]first",
                ))
            })
            .await
            .unwrap();
        assert!(!unchanged.has_translation);
        assert_eq!(unchanged.source, LyricsSource::Cache);
        let again = LyricsService::new(storage)
            .get_or_refresh("untranslated", 17, async {
                panic!("already checked for YRC translations")
            })
            .await
            .unwrap();
        assert_eq!(again.lines[0].romanized_text.as_deref(), Some("first"));
    }

    #[test]
    fn exact_song_match_rejects_ambiguity() {
        let v =
            serde_json::json!([{"id":1,"name":"a","artists":[{"name":"b"}],"album":{"name":"c"}}]);
        assert_eq!(match_song_id(&v, "a", "b", "c"), Some(1));
        assert_eq!(match_song_id(&v, "a", "wrong", "c"), None);
    }
    #[test]
    fn progress_is_only_sent_for_drift() {
        let a = MusicState {
            track_key: Some("t".into()),
            playback_state: PlaybackState::Playing,
            playback_rate: 1.0,
            duration_ms: 10000,
            ..Default::default()
        };
        let mut b = a.clone();
        b.server_timestamp_ms = 1000;
        b.position_ms = 1400;
        assert!(music_event(&a, &b).is_none());
        b.position_ms = 1401;
        assert!(matches!(
            music_event(&a, &b),
            Some(DomainEvent::MusicProgressUpdated { .. })
        ));
    }
}
