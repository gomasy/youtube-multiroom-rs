//! Named playlists: their lifecycle, and which tracks belong to them.

use super::{
    AppError, AppResult, TrackIdsRequest, client_locale, playlist_or_404, track_or_404,
    written_or_err,
};
use crate::state::{AppState, FetchMode, PlaylistJson, PlaylistNameError, ReorderOutcome};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Json;
use rust_i18n::t;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// GET /api/playlists
pub async fn list_playlists(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "playlists": state.playlists_json().await }))
}

/// Body of both endpoints that name a playlist: create and rename.
#[derive(Deserialize)]
pub struct PlaylistNameRequest {
    name: String,
}

/// POST /api/playlists
pub async fn create_playlist(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PlaylistNameRequest>,
) -> AppResult<Json<Value>> {
    let playlist = state.create_playlist(&req.name).await.map_err(name_error)?;
    state.broadcast_playlists().await;
    let playlist = PlaylistJson { playlist, count: 0 };
    Ok(Json(json!({ "status": "ok", "playlist": playlist })))
}

/// PATCH /api/playlists/:id
pub async fn rename_playlist(
    State(state): State<Arc<AppState>>,
    Path(playlist_id): Path<String>,
    Json(req): Json<PlaylistNameRequest>,
) -> AppResult<Json<Value>> {
    state
        .rename_playlist(&playlist_id, &req.name)
        .await
        .map_err(name_error)?;
    state.broadcast_playlists().await;
    Ok(Json(json!({ "status": "ok" })))
}

fn name_error(e: PlaylistNameError) -> AppError {
    match e {
        PlaylistNameError::Invalid => AppError::bad_request("Invalid playlist name"),
        PlaylistNameError::Taken => AppError::conflict("A playlist with this name already exists"),
        PlaylistNameError::NotFound => AppError::not_found("Playlist not found"),
        PlaylistNameError::Failed => AppError::internal("Failed to save playlist"),
    }
}

#[derive(Deserialize)]
pub struct PlaylistReorderRequest {
    playlist_id: String,
    new_index: usize,
}

/// POST /api/playlists/reorder
pub async fn reorder_playlist(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PlaylistReorderRequest>,
) -> AppResult<Json<Value>> {
    match state.move_playlist(&req.playlist_id, req.new_index).await {
        ReorderOutcome::Moved => {}
        ReorderOutcome::NotInList => return Err(AppError::not_found("Playlist not found")),
        ReorderOutcome::Failed => return Err(AppError::internal("Failed to save playlist order")),
    }
    state.broadcast_playlists().await;
    Ok(Json(json!({ "status": "ok" })))
}

#[derive(Deserialize)]
pub struct PlaylistDeleteQuery {
    /// Also delete its tracks, except those another playlist lists.
    #[serde(default)]
    tracks: bool,
}

/// DELETE /api/playlists/:id?tracks=true
pub async fn delete_playlist(
    State(state): State<Arc<AppState>>,
    Path(playlist_id): Path<String>,
    Query(query): Query<PlaylistDeleteQuery>,
) -> AppResult<Json<Value>> {
    let outcome = if query.tracks {
        state
            .delete_playlist_and_tracks(&playlist_id)
            .await
            .map_err(|e| {
                tracing::warn!("Redis error deleting playlist {playlist_id} with tracks: {e}");
                AppError::internal("Failed to delete playlist")
            })?
    } else {
        state.delete_playlist(&playlist_id).await.then_some((0, 0))
    };
    let (deleted, kept) = outcome.ok_or_else(|| AppError::not_found("Playlist not found"))?;
    // Kept tracks return to the library view; deleted ones may leave devices.
    if deleted > 0 {
        state.broadcast_track_removal().await;
    } else {
        state.broadcast_playlist_membership().await;
    }
    // The active scope reverts to the full library if it pointed here.
    state.broadcast_active_playlist().await;
    Ok(Json(
        json!({ "status": "ok", "deleted": deleted, "kept": kept }),
    ))
}

#[derive(Deserialize)]
pub struct PlaylistSyncRequest {
    /// Register the new videos without downloading them.
    #[serde(default)]
    stream: bool,
}

/// POST /api/playlists/:id/sync
///
/// Reads the playlist's YouTube source and replies with how many videos are
/// new; fetching them runs in the background.
pub async fn sync_playlist(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(playlist_id): Path<String>,
    Json(req): Json<PlaylistSyncRequest>,
) -> AppResult<Json<Value>> {
    let playlist = state
        .get_playlist(&playlist_id)
        .await
        .ok_or_else(|| AppError::not_found("Playlist not found"))?;
    if playlist.source.is_none() {
        return Err(AppError::bad_request(
            "Playlist was not imported from YouTube",
        ));
    }
    if state.playlist_import_running(&playlist_id) {
        return Err(AppError::conflict("Playlist is already being synced"));
    }
    let cancel = state.download_token().await;
    let info = state
        .sync_playlist(&playlist, FetchMode::new(req.stream), &cancel)
        .await
        .map_err(|e| AppError::internal(e.to_string()))?;
    let locale = client_locale(&headers);
    let message = if info.total == 0 {
        t!("api_playlist_sync_up_to_date", locale = &locale)
    } else {
        t!(
            "api_playlist_sync_started",
            locale = &locale,
            count = info.total
        )
    };
    Ok(Json(json!({
        "status": "ok",
        "total": info.total,
        "message": message,
    })))
}

#[derive(Deserialize)]
pub struct PlaylistTrackRequest {
    track_id: String,
}

/// POST /api/playlists/:id/tracks
pub async fn add_playlist_track(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(playlist_id): Path<String>,
    Json(req): Json<PlaylistTrackRequest>,
) -> AppResult<Json<Value>> {
    playlist_or_404(&state, &playlist_id).await?;
    let track = track_or_404(&state, &req.track_id).await?;
    written_or_err(
        state.add_playlist_track(&playlist_id, &track.id).await,
        "Playlist not found",
        "Failed to add track to playlist",
    )?;
    state.broadcast_playlist_membership().await;
    let locale = client_locale(&headers);
    Ok(Json(json!({
        "status": "ok",
        "message": t!("api_added_to_playlist", locale = &locale, title = &track.title),
    })))
}

/// DELETE /api/playlists/:id/tracks/:track_id
pub async fn remove_playlist_track(
    State(state): State<Arc<AppState>>,
    Path((playlist_id, track_id)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    playlist_or_404(&state, &playlist_id).await?;
    if !state.remove_playlist_track(&playlist_id, &track_id).await {
        return Err(AppError::not_found("Track not in playlist"));
    }
    state.broadcast_playlist_membership().await;
    Ok(Json(json!({ "status": "ok" })))
}

/// POST /api/playlists/:id/tracks/bulk
pub async fn bulk_add_playlist_tracks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(playlist_id): Path<String>,
    Json(req): Json<TrackIdsRequest>,
) -> AppResult<Json<Value>> {
    playlist_or_404(&state, &playlist_id).await?;
    // Repeats are dropped: the script moves an already-listed track to the
    // end, so one would reorder the playlist against the request.
    let track_ids = req.known_ids(&state).await;
    let ids: Vec<&str> = track_ids.iter().map(String::as_str).collect();
    let (added, outcome) = state.add_playlist_tracks(&playlist_id, &ids).await;

    // Whatever landed before a failure is real, so clients are told about it
    // even when the request as a whole is reported as failed.
    if added > 0 {
        state.broadcast_playlist_membership().await;
    }
    written_or_err(
        outcome,
        "Playlist not found",
        "Failed to add tracks to playlist",
    )?;
    let locale = client_locale(&headers);
    Ok(Json(json!({
        "status": "ok",
        "added": added,
        "message": t!("api_bulk_added_to_playlist", locale = &locale, count = added),
    })))
}

/// POST /api/playlists/:id/tracks/bulk-remove
pub async fn bulk_remove_playlist_tracks(
    State(state): State<Arc<AppState>>,
    Path(playlist_id): Path<String>,
    Json(req): Json<TrackIdsRequest>,
) -> AppResult<Json<Value>> {
    playlist_or_404(&state, &playlist_id).await?;
    let removed = state
        .remove_playlist_tracks(&playlist_id, &req.track_ids)
        .await
        .map_err(|e| {
            tracing::warn!("Redis error removing tracks from playlist {playlist_id}: {e}");
            AppError::internal("Failed to remove tracks from playlist")
        })?;
    if removed > 0 {
        state.broadcast_playlist_membership().await;
    }
    Ok(Json(json!({ "status": "ok", "removed": removed })))
}
