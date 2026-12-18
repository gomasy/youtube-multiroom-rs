//! Named playlists, the active playback scope, and importing a YouTube
//! playlist into a local one.

use super::download::FetchMode;
use super::job::{VideoJob, Visited};
use super::matching::{best_scored, fold, match_score};
use super::model::{
    AudioTrack, Playlist, PlaylistImportInfo, PlaylistJson, PlaylistNameError, ReorderOutcome,
    WriteOutcome,
};
use super::progress::playlist_progress_key;
use super::track::move_id;
use super::url::{is_playlist_id, is_video_id};
use super::ytdlp::{DownloadError, run_yt_dlp_cancellable};
use super::{
    AppState, REDIS_KEY_ACTIVE_PLAYLIST, REDIS_KEY_PLAYLISTS, REDIS_KEY_PLAYLISTS_ORDER, now_f64,
    playlist_key, since_epoch,
};
use super::{redis_or, warn_redis};
use redis::AsyncCommands;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use tokio::time;
use tokio_util::sync::CancellationToken;

const PLAYLIST_NAME_MAX_CHARS: usize = 100;
/// Cap for playlist import to avoid expanding effectively-infinite mix lists.
const PLAYLIST_IMPORT_MAX: usize = 100;
/// How many source entries a sync scans; it still fetches at most
/// `PLAYLIST_IMPORT_MAX` per run.
const PLAYLIST_SYNC_SCAN_MAX: usize = 500;
const PLAYLIST_FLAT_TIMEOUT_SECS: u64 = 60;
/// Track ids appended per script invocation. Bounded because Redis runs a
/// script to completion and each id costs a list-scanning LREM.
const PLAYLIST_APPEND_CHUNK: usize = 100;

/// Append tracks only while the playlist is still registered. The list key is
/// created implicitly by RPUSH, so an unguarded append would resurrect a
/// playlist's track list after the playlist itself was deleted. Each id is
/// removed before it is pushed, so one already listed moves to the end.
/// KEYS: playlists hash, playlist track list. ARGV: playlist id, then track ids.
/// Returns 1 when appended, 0 when the playlist is gone.
static ADD_PLAYLIST_TRACKS_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r"
        if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 0 then
            return 0
        end
        for i = 2, #ARGV do
            redis.call('LREM', KEYS[2], 0, ARGV[i])
            redis.call('RPUSH', KEYS[2], ARGV[i])
        end
        return 1
        ",
    )
});

/// Videos an import or sync already added, so a sync does not fetch a track
/// removed locally again.
fn playlist_seen_key(playlist_id: &str) -> String {
    format!("{}_seen:{playlist_id}", super::REDIS_PLAYLIST_PREFIX)
}

/// Marks a playlist as being filled for as long as its worker holds this.
struct ImportingGuard(Arc<AppState>, String);

impl Drop for ImportingGuard {
    fn drop(&mut self) {
        self.0.importing().remove(&self.1);
    }
}

impl AppState {
    fn importing(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.importing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn playlist_import_running(&self, playlist_id: &str) -> bool {
        self.importing().contains(playlist_id)
    }

    /// None when a worker is already filling this playlist.
    fn claim_import(self: &Arc<Self>, playlist_id: &str) -> Option<ImportingGuard> {
        self.importing()
            .insert(playlist_id.to_string())
            .then(|| ImportingGuard(self.clone(), playlist_id.to_string()))
    }

    /// Create a playlist. The name is trimmed, must be 1–PLAYLIST_NAME_MAX_CHARS
    /// chars, and must not belong to another playlist.
    pub async fn create_playlist(&self, name: &str) -> Result<Playlist, PlaylistNameError> {
        let name = valid_playlist_name(name).ok_or(PlaylistNameError::Invalid)?;
        let _guard = self.playlist_name_lock.lock().await;
        if self.playlist_named(name).await.is_some() {
            return Err(PlaylistNameError::Taken);
        }
        self.insert_playlist(name).await
    }

    /// The playlist with this name, created if there is none. Returns whether
    /// it was created. Used by the imports, which add to a same-named playlist
    /// rather than fail.
    pub(crate) async fn find_or_create_playlist(
        &self,
        name: &str,
    ) -> Result<(Playlist, bool), PlaylistNameError> {
        let name = valid_playlist_name(name).ok_or(PlaylistNameError::Invalid)?;
        let _guard = self.playlist_name_lock.lock().await;
        if let Some(existing) = self.playlist_named(name).await {
            return Ok((existing, false));
        }
        Ok((self.insert_playlist(name).await?, true))
    }

    /// Rename a playlist. Keeping its own name is not a conflict.
    pub async fn rename_playlist(
        &self,
        playlist_id: &str,
        name: &str,
    ) -> Result<(), PlaylistNameError> {
        let name = valid_playlist_name(name).ok_or(PlaylistNameError::Invalid)?;
        let _guard = self.playlist_name_lock.lock().await;
        let mut playlist = self
            .get_playlist(playlist_id)
            .await
            .ok_or(PlaylistNameError::NotFound)?;
        if self
            .playlist_named(name)
            .await
            .is_some_and(|other| other.id != playlist_id)
        {
            return Err(PlaylistNameError::Taken);
        }
        playlist.name = name.to_string();
        self.write_playlist(&playlist).await
    }

    /// The oldest playlist with this name. Older data may hold duplicates.
    async fn playlist_named(&self, name: &str) -> Option<Playlist> {
        self.playlists()
            .await
            .into_iter()
            .filter(|p| p.name == name)
            .min_by(|a, b| a.created_at.total_cmp(&b.created_at))
    }

    /// Callers hold `playlist_name_lock` and have checked the name is free.
    async fn insert_playlist(&self, name: &str) -> Result<Playlist, PlaylistNameError> {
        let playlist = Playlist {
            id: new_playlist_id(),
            name: name.to_string(),
            created_at: now_f64(),
            source: None,
        };
        self.write_playlist(&playlist).await?;
        Ok(playlist)
    }

    /// Set a playlist's source unless it has one (the first link wins), and
    /// return whether it was written. A non-playlist ID is ignored: the value
    /// ends up in a URL handed to yt-dlp.
    pub(crate) async fn link_playlist_source(&self, playlist_id: &str, list_id: &str) -> bool {
        if !is_playlist_id(list_id) {
            return false;
        }
        // Serialized with rename, the other read-modify-write of this entry.
        let _guard = self.playlist_name_lock.lock().await;
        let Some(mut playlist) = self.get_playlist(playlist_id).await else {
            return false;
        };
        if playlist.source.is_some() {
            return false;
        }
        playlist.source = Some(list_id.to_string());
        self.write_playlist(&playlist).await.is_ok()
    }

    async fn write_playlist(&self, playlist: &Playlist) -> Result<(), PlaylistNameError> {
        let json_str = serialize_playlist(playlist).ok_or(PlaylistNameError::Failed)?;
        let mut conn = self.redis.clone();
        conn.hset::<_, _, _, ()>(REDIS_KEY_PLAYLISTS, &playlist.id, json_str)
            .await
            .map_err(|e| {
                tracing::warn!("Redis error writing playlist {}: {e}", playlist.id);
                PlaylistNameError::Failed
            })
    }

    pub async fn get_playlist(&self, playlist_id: &str) -> Option<Playlist> {
        let mut conn = self.redis.clone();
        redis_or!(
            "reading playlist {playlist_id}",
            conn.hget::<_, _, Option<String>>(REDIS_KEY_PLAYLISTS, playlist_id)
                .await,
            None
        )
        .and_then(|s| serde_json::from_str(&s).ok())
    }

    /// Whether a playlist is registered. A Redis error reports "gone" so
    /// callers 404.
    pub async fn playlist_exists(&self, playlist_id: &str) -> bool {
        let mut conn = self.redis.clone();
        redis_or!(
            "checking playlist {playlist_id}",
            conn.hexists(REDIS_KEY_PLAYLISTS, playlist_id).await,
            false
        )
    }

    /// Return all playlists in display order.
    pub async fn playlists(&self) -> Vec<Playlist> {
        redis_or!("listing playlists", self.try_playlists().await, Vec::new())
    }

    async fn try_playlists(&self) -> redis::RedisResult<Vec<Playlist>> {
        let mut pipe = redis::pipe();
        pipe.hgetall(REDIS_KEY_PLAYLISTS)
            .lrange(REDIS_KEY_PLAYLISTS_ORDER, 0, -1);
        let mut conn = self.redis.clone();
        let (all, order): (HashMap<String, String>, Vec<String>) =
            pipe.query_async(&mut conn).await?;
        let playlists = all
            .values()
            .filter_map(|s| serde_json::from_str(s).ok())
            .collect();
        Ok(in_display_order(playlists, &order))
    }

    /// Move a playlist to `new_index` (0-based, clamped) in the display order.
    pub async fn move_playlist(&self, playlist_id: &str, new_index: usize) -> ReorderOutcome {
        let _guard = self.order_lock.lock().await;
        let Ok(playlists) = self.try_playlists().await else {
            return ReorderOutcome::Failed;
        };
        let mut ids: Vec<String> = playlists.into_iter().map(|p| p.id).collect();
        if !move_id(&mut ids, playlist_id, new_index) {
            return ReorderOutcome::NotInList;
        }
        if self.write_order_list(REDIS_KEY_PLAYLISTS_ORDER, &ids).await {
            ReorderOutcome::Moved
        } else {
            ReorderOutcome::Failed
        }
    }

    /// The playlist a spoken phrase names, or None if none is close enough.
    /// Ties go to the first in display order, the order `playlists` returns.
    pub async fn find_playlist(&self, name: &str) -> Option<Playlist> {
        let folded = fold(name);
        best_scored(self.playlists().await, |playlist| {
            match_score(&playlist.name, &folded)
        })
    }

    /// The first track of a playlist that still resolves, where playing it by
    /// name starts.
    pub async fn first_playlist_track(&self, playlist_id: &str) -> Option<AudioTrack> {
        for track_id in self.playlist_track_ids(playlist_id).await {
            if let Some(track) = self.get_track(&track_id).await {
                return Some(track);
            }
        }
        None
    }

    /// Delete a playlist. Also removes its track list and clears the active playlist
    /// setting if it pointed here (tracks themselves are not deleted). Returns false if not found.
    pub async fn delete_playlist(&self, playlist_id: &str) -> bool {
        let mut conn = self.redis.clone();
        let removed: i64 = redis_or!(
            "deleting playlist {playlist_id}",
            conn.hdel(REDIS_KEY_PLAYLISTS, playlist_id).await,
            0
        );
        if removed == 0 {
            return false;
        }
        // A stale id left in the order is ignored on read.
        warn_redis!(
            "deleting playlist tracks for {playlist_id}",
            redis::pipe()
                .del(&[playlist_key(playlist_id), playlist_seen_key(playlist_id)])
                .ignore()
                .lrem(REDIS_KEY_PLAYLISTS_ORDER, 0, playlist_id)
                .ignore()
                .query_async(&mut conn)
                .await
        );
        // If this was the active playlist, revert to the full library
        if self.raw_active_playlist().await.as_deref() == Some(playlist_id) {
            warn_redis!(
                "clearing active playlist",
                conn.del(REDIS_KEY_ACTIVE_PLAYLIST).await
            );
        }
        true
    }

    /// Delete a playlist and its tracks, keeping those another playlist lists.
    /// Returns (deleted, kept), or None if not found. Memberships are read
    /// before deleting, so a failed read deletes nothing.
    pub async fn delete_playlist_and_tracks(
        &self,
        playlist_id: &str,
    ) -> redis::RedisResult<Option<(usize, usize)>> {
        let playlists = self.try_playlists().await?;
        let memberships = self.try_playlist_memberships(&playlists).await?;
        let mut track_ids = None;
        let mut filed = HashSet::new();
        for (playlist, ids) in playlists.iter().zip(memberships) {
            if playlist.id == playlist_id {
                track_ids = Some(ids);
            } else {
                filed.extend(ids);
            }
        }
        let Some(track_ids) = track_ids else {
            return Ok(None);
        };
        if !self.delete_playlist(playlist_id).await {
            return Ok(None);
        }
        let (kept, doomed): (Vec<_>, Vec<_>) =
            track_ids.into_iter().partition(|id| filed.contains(id));
        Ok(Some((self.remove_tracks(&doomed).await, kept.len())))
    }

    /// Append a track to an existing playlist, moving it to the end if already
    /// present. [`WriteOutcome::Gone`] means the playlist no longer exists: the
    /// check and the mutation are atomic, so a slow background import cannot
    /// recreate a playlist deleted meanwhile.
    pub async fn add_playlist_track(&self, playlist_id: &str, track_id: &str) -> WriteOutcome {
        self.add_playlist_tracks(playlist_id, std::slice::from_ref(&track_id))
            .await
            .1
    }

    /// Append tracks in the order given, moving any already listed to the end.
    /// Returns how many landed and why it stopped: a failed chunk leaves the
    /// earlier ones in place. `order_lock` is taken per chunk so a large
    /// import cannot lock reordering out.
    pub async fn add_playlist_tracks(
        &self,
        playlist_id: &str,
        track_ids: &[&str],
    ) -> (usize, WriteOutcome) {
        let mut written = 0;
        for chunk in track_ids.chunks(PLAYLIST_APPEND_CHUNK) {
            match self.append_playlist_chunk(playlist_id, chunk).await {
                WriteOutcome::Written => written += chunk.len(),
                stopped => return (written, stopped),
            }
        }
        (written, WriteOutcome::Written)
    }

    async fn append_playlist_chunk(&self, playlist_id: &str, track_ids: &[&str]) -> WriteOutcome {
        // Serialized with reorder's read-then-replace.
        let _guard = self.order_lock.lock().await;
        let mut conn = self.redis.clone();
        let mut invocation = ADD_PLAYLIST_TRACKS_SCRIPT.prepare_invoke();
        invocation
            .key(REDIS_KEY_PLAYLISTS)
            .key(playlist_key(playlist_id))
            .arg(playlist_id);
        for track_id in track_ids {
            invocation.arg(*track_id);
        }
        match invocation.invoke_async::<i64>(&mut conn).await {
            Ok(1) => WriteOutcome::Written,
            Ok(_) => WriteOutcome::Gone,
            Err(e) => {
                tracing::warn!("Redis error adding tracks to playlist {playlist_id}: {e}");
                WriteOutcome::Failed
            }
        }
    }

    /// Remove a track from a playlist. Returns false if not found.
    pub async fn remove_playlist_track(&self, playlist_id: &str, track_id: &str) -> bool {
        // Serialized with reorder's read-then-replace.
        let _guard = self.order_lock.lock().await;
        let mut conn = self.redis.clone();
        redis_or!(
            "removing track from playlist {playlist_id}",
            conn.lrem::<_, _, i64>(playlist_key(playlist_id), 0, track_id)
                .await,
            0
        ) > 0
    }

    /// Remove multiple tracks from one playlist without touching the library,
    /// cache files, queues, or any other playlist.
    pub async fn remove_playlist_tracks(
        &self,
        playlist_id: &str,
        track_ids: &[String],
    ) -> redis::RedisResult<u64> {
        let unique_ids: HashSet<&str> = track_ids.iter().map(String::as_str).collect();
        if unique_ids.is_empty() {
            return Ok(0);
        }

        // Serialized with reorder's read-then-replace.
        let _guard = self.order_lock.lock().await;
        let key = playlist_key(playlist_id);
        let mut pipe = redis::pipe();
        pipe.atomic();
        for track_id in unique_ids {
            pipe.lrem(&key, 0, track_id);
        }
        let mut conn = self.redis.clone();
        let removed: Vec<u64> = pipe.query_async(&mut conn).await?;
        Ok(removed.into_iter().sum())
    }

    pub(crate) async fn playlist_track_ids(&self, playlist_id: &str) -> Vec<String> {
        let mut conn = self.redis.clone();
        redis_or!(
            "reading playlist {playlist_id}",
            conn.lrange(playlist_key(playlist_id), 0, -1).await,
            Vec::new()
        )
    }

    /// Return playlist tracks in playlist order (deleted tracks are skipped).
    pub async fn list_playlist_tracks(&self, playlist_id: &str) -> Vec<AudioTrack> {
        let ids = self.playlist_track_ids(playlist_id).await;
        let mut by_id = self.fetch_tracks_for(ids.iter()).await;
        ids.iter().filter_map(|id| by_id.remove(id)).collect()
    }

    /// Each playlist's track ids, in one pipeline round-trip. A failed read
    /// reports every playlist as empty.
    pub(crate) async fn playlist_memberships(&self, playlists: &[Playlist]) -> Vec<Vec<String>> {
        redis_or!(
            "reading playlist tracks",
            self.try_playlist_memberships(playlists).await,
            vec![Vec::new(); playlists.len()]
        )
    }

    async fn try_playlist_memberships(
        &self,
        playlists: &[Playlist],
    ) -> redis::RedisResult<Vec<Vec<String>>> {
        if playlists.is_empty() {
            return Ok(Vec::new());
        }
        let mut pipe = redis::pipe();
        for playlist in playlists {
            pipe.lrange(playlist_key(&playlist.id), 0, -1);
        }
        pipe.query_async(&mut self.redis.clone()).await
    }

    /// Every track id some playlist holds.
    pub(crate) async fn filed_track_ids(&self) -> HashSet<String> {
        let playlists = self.playlists().await;
        let memberships = self.playlist_memberships(&playlists).await;
        memberships.into_iter().flatten().collect()
    }

    /// Return all playlists with metadata and track counts in display order (API/WS wire format).
    pub async fn playlists_json(&self) -> Value {
        let playlists = self.playlists().await;
        if playlists.is_empty() {
            return json!([]);
        }

        // Fetch track counts in a single pipeline round-trip
        let mut pipe = redis::pipe();
        for playlist in &playlists {
            pipe.llen(playlist_key(&playlist.id));
        }
        let mut conn = self.redis.clone();
        let counts: Vec<usize> = redis_or!(
            "reading playlist counts",
            pipe.query_async(&mut conn).await,
            vec![0; playlists.len()]
        );

        let list: Vec<PlaylistJson> = playlists
            .into_iter()
            .zip(counts)
            .map(|(playlist, count)| PlaylistJson { playlist, count })
            .collect();
        json!(list)
    }

    /// Return the saved active playlist ID (no existence check).
    async fn raw_active_playlist(&self) -> Option<String> {
        let mut conn = self.redis.clone();
        redis_or!(
            "reading active playlist",
            conn.get::<_, Option<String>>(REDIS_KEY_ACTIVE_PLAYLIST)
                .await,
            None
        )
    }

    /// Active playlist ID for loop/shuffle scope. Returns None (= full library)
    /// if unset or if the referenced playlist has been deleted.
    pub async fn active_playlist(&self) -> Option<String> {
        let id = self.raw_active_playlist().await?;
        self.playlist_exists(&id).await.then_some(id)
    }

    /// Set the active playlist (None reverts to full library).
    /// Returns false for nonexistent playlists or Redis errors.
    pub async fn set_active_playlist(&self, playlist_id: Option<&str>) -> bool {
        let mut conn = self.redis.clone();
        let result = match playlist_id {
            Some(pid) => {
                if !self.playlist_exists(pid).await {
                    return false;
                }
                conn.set::<_, _, ()>(REDIS_KEY_ACTIVE_PLAYLIST, pid).await
            }
            None => conn.del::<_, ()>(REDIS_KEY_ACTIVE_PLAYLIST).await,
        };
        redis_or!("writing active playlist", result.map(|()| true), false)
    }

    /// Flat-expand a YouTube playlist and start importing it in the background
    /// into a local playlist of the same name (created if absent), returning
    /// that name and the item count.
    pub async fn import_playlist(
        self: &Arc<Self>,
        list_id: &str,
        mode: FetchMode,
        cancel: &CancellationToken,
    ) -> Result<PlaylistImportInfo, DownloadError> {
        let work = self.expand_and_start_import(list_id, mode, cancel);
        self.with_progress(&playlist_progress_key(list_id), list_id, work)
            .await
    }

    async fn expand_and_start_import(
        self: &Arc<Self>,
        list_id: &str,
        mode: FetchMode,
        cancel: &CancellationToken,
    ) -> Result<PlaylistImportInfo, DownloadError> {
        let (title, video_ids) = expand_playlist(list_id, PLAYLIST_IMPORT_MAX, cancel).await?;
        if video_ids.is_empty() {
            return Err("Playlist has no importable videos".into());
        }

        // Truncate playlist name to the creation limit (fall back to list ID if title is unknown)
        let name: String = title
            .as_deref()
            .unwrap_or(list_id)
            .chars()
            .take(PLAYLIST_NAME_MAX_CHARS)
            .collect();

        DownloadError::check(cancel)?;
        // Append to an existing playlist with the same name (avoid duplicates on re-import)
        let (playlist, created) = self
            .find_or_create_playlist(&name)
            .await
            .map_err(|_| "Failed to create playlist")?;
        // Also links an existing playlist that has no source yet.
        let linked = self.link_playlist_source(&playlist.id, list_id).await;
        if created || linked {
            self.broadcast_playlists().await;
        }

        let total = self
            .start_import_worker(playlist, video_ids, mode, cancel)
            .await?;
        Ok(PlaylistImportInfo { name, total })
    }

    /// Append the videos a playlist's source lists that it neither holds nor
    /// was given before, at most `PLAYLIST_IMPORT_MAX` per run. Additive:
    /// nothing is removed or reordered. Reports zero when nothing is new.
    pub async fn sync_playlist(
        self: &Arc<Self>,
        playlist: &Playlist,
        mode: FetchMode,
        cancel: &CancellationToken,
    ) -> Result<PlaylistImportInfo, DownloadError> {
        let list_id = playlist
            .source
            .as_deref()
            .ok_or("Playlist has no YouTube source")?;
        let work = self.expand_and_start_sync(playlist, list_id, mode, cancel);
        self.with_progress(&playlist_progress_key(list_id), &playlist.name, work)
            .await
    }

    async fn expand_and_start_sync(
        self: &Arc<Self>,
        playlist: &Playlist,
        list_id: &str,
        mode: FetchMode,
        cancel: &CancellationToken,
    ) -> Result<PlaylistImportInfo, DownloadError> {
        let (_, video_ids) = expand_playlist(list_id, PLAYLIST_SYNC_SCAN_MAX, cancel).await?;
        let mut held: HashSet<String> = self
            .playlist_track_ids(&playlist.id)
            .await
            .into_iter()
            .collect();
        let mut conn = self.redis.clone();
        let seen: Vec<String> = redis_or!(
            "reading synced videos",
            conn.smembers(playlist_seen_key(&playlist.id)).await,
            Vec::new()
        );
        held.extend(seen);
        let fresh = unheld_ids(video_ids, &held, PLAYLIST_IMPORT_MAX);

        let total = if fresh.is_empty() {
            0
        } else {
            self.start_import_worker(playlist.clone(), fresh, mode, cancel)
                .await?
        };
        Ok(PlaylistImportInfo {
            name: playlist.name.clone(),
            total,
        })
    }

    /// Spawn the job that fetches `video_ids` one at a time and appends each
    /// to `playlist`, returning how many it will visit.
    async fn start_import_worker(
        self: &Arc<Self>,
        playlist: Playlist,
        video_ids: Vec<String>,
        mode: FetchMode,
        cancel: &CancellationToken,
    ) -> Result<usize, DownloadError> {
        // Spawning the worker is the commit point. The slow Redis work before
        // it stays outside the lock so Stop all is never blocked from
        // terminating unrelated processes.
        let _commit_guard = self.download_cancel.lock().await;
        // A newly created playlist may already be visible to another client;
        // left empty rather than risk deleting their changes.
        DownloadError::check(cancel)?;
        let importing = self
            .claim_import(&playlist.id)
            .ok_or("This playlist is already being imported into")?;
        let total = video_ids.len();
        let state = self.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _importing = importing;
            let job = VideoJob::new(
                format!("Playlist import '{}'", playlist.name),
                "imported",
                "deleted while downloading",
            );
            let (state, cancel, playlist) = (&state, &cancel, &playlist);
            job.run(&video_ids, cancel, |video_id| async move {
                let track = state.extract_audio(&video_id, mode, cancel).await?;
                match state.add_playlist_track(&playlist.id, &track.id).await {
                    WriteOutcome::Written => {
                        let mut conn = state.redis.clone();
                        warn_redis!(
                            "recording synced video {video_id}",
                            conn.sadd(playlist_seen_key(&playlist.id), &video_id).await
                        );
                        state.broadcast_playlist_membership().await;
                        Ok(Visited::Done)
                    }
                    // Nowhere left to put the remaining videos.
                    WriteOutcome::Gone => Ok(Visited::Stop("the playlist was deleted".to_string())),
                    // Names the video; the Redis error itself is already logged.
                    WriteOutcome::Failed => {
                        tracing::warn!(
                            "Playlist import '{}': failed to add {video_id}",
                            playlist.name
                        );
                        Ok(Visited::Skipped)
                    }
                }
            })
            .await;
        });

        Ok(total)
    }
}

/// Flat-expand a YouTube playlist's first `max_items` entries into its title
/// and its video ids, in order and without repeats.
async fn expand_playlist(
    list_id: &str,
    max_items: usize,
    cancel: &CancellationToken,
) -> Result<(Option<String>, Vec<String>), DownloadError> {
    let url = format!("https://www.youtube.com/playlist?list={list_id}");
    let items = format!("1:{max_items}");
    let stdout = run_yt_dlp_cancellable(
        &[
            "--dump-single-json",
            "--flat-playlist",
            "--playlist-items",
            &items,
            &url,
        ],
        time::Duration::from_secs(PLAYLIST_FLAT_TIMEOUT_SECS),
        Some(cancel),
    )
    .await
    .map_err(|e| e.context("Failed to expand playlist"))?;
    let meta: Value = serde_json::from_slice(&stdout)
        .map_err(|e| format!("Failed to parse playlist metadata: {e}"))?;
    DownloadError::check(cancel)?;

    // Exclude non-video entries and duplicates (same video appearing multiple times)
    let mut seen: HashSet<&str> = HashSet::new();
    let video_ids = meta["entries"]
        .as_array()
        .map_or(&[][..], |v| v)
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .filter(|id| is_video_id(id) && seen.insert(id))
        .map(str::to_string)
        .collect();
    let title = meta["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    Ok((title, video_ids))
}

/// `playlists` in the order `order` lists them, followed by those it does not
/// list, oldest first. Ids naming no playlist are ignored, and a repeated id
/// keeps its first position.
fn in_display_order(mut playlists: Vec<Playlist>, order: &[String]) -> Vec<Playlist> {
    let mut rank: HashMap<&str, usize> = HashMap::with_capacity(order.len());
    for (i, id) in order.iter().enumerate() {
        rank.entry(id.as_str()).or_insert(i);
    }
    let rank_of = |p: &Playlist| rank.get(p.id.as_str()).copied().unwrap_or(usize::MAX);
    playlists.sort_by(|a, b| {
        rank_of(a)
            .cmp(&rank_of(b))
            .then_with(|| a.created_at.total_cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    playlists
}

/// The first `limit` ids of `listed` not in `held`, in source order.
fn unheld_ids(listed: Vec<String>, held: &HashSet<String>, limit: usize) -> Vec<String> {
    listed
        .into_iter()
        .filter(|id| !held.contains(id))
        .take(limit)
        .collect()
}

/// Trim a playlist name and accept it only if non-empty and within the length
/// cap.
fn valid_playlist_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= PLAYLIST_NAME_MAX_CHARS).then_some(name)
}

fn serialize_playlist(playlist: &Playlist) -> Option<String> {
    serde_json::to_string(playlist)
        .inspect_err(|e| tracing::warn!("Failed to serialize playlist {}: {e}", playlist.id))
        .ok()
}

/// Generate a playlist ID ("pl" + time-derived value; unique enough for creation frequency).
fn new_playlist_id() -> String {
    let d = since_epoch();
    format!("pl{:x}{:05x}", d.as_millis(), d.subsec_nanos() & 0xfffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_ids_are_distinct() {
        // Consecutive calls must not collide (nanosecond precision)
        let a = new_playlist_id();
        assert_ne!(a, new_playlist_id());
        assert!(a.starts_with("pl"));
    }

    #[test]
    fn a_sync_takes_only_what_the_playlist_lacks() {
        let listed: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
        let held: HashSet<String> = ["b", "d"].map(String::from).into();
        // Held ids do not count against the limit
        assert_eq!(unheld_ids(listed.clone(), &held, 2), ["a", "c"]);
        assert_eq!(unheld_ids(listed.clone(), &held, 10), ["a", "c", "e"]);
        let all: HashSet<String> = listed.iter().cloned().collect();
        assert!(unheld_ids(listed, &all, 10).is_empty());
    }

    #[test]
    fn the_stored_order_leads_and_unlisted_playlists_follow_by_age() {
        let playlist = |id: &str, created_at: f64| Playlist {
            id: id.to_string(),
            name: id.to_string(),
            created_at,
            source: None,
        };
        let playlists = vec![
            playlist("a", 1.0),
            playlist("b", 2.0),
            playlist("c", 3.0),
            playlist("d", 4.0),
        ];
        let order = super::super::ids(&["c", "gone", "a", "c"]);
        let ids: Vec<String> = in_display_order(playlists, &order)
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, ["c", "a", "b", "d"]);
    }

    #[test]
    fn playlist_names_are_trimmed_and_length_capped() {
        assert_eq!(valid_playlist_name("  Mix  "), Some("Mix"));
        assert_eq!(valid_playlist_name(""), None);
        assert_eq!(valid_playlist_name("   "), None);

        // The cap counts characters, not bytes, so a multi-byte name is
        // accepted right up to the same limit as an ASCII one
        let kana = "あ".repeat(PLAYLIST_NAME_MAX_CHARS);
        assert_eq!(valid_playlist_name(&kana).map(str::len), Some(kana.len()));
        assert_eq!(
            valid_playlist_name(&"あ".repeat(PLAYLIST_NAME_MAX_CHARS + 1)),
            None
        );
        assert_eq!(
            valid_playlist_name(&"a".repeat(PLAYLIST_NAME_MAX_CHARS + 1)),
            None
        );
    }
}
