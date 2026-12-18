import { useEffect, useState } from "react";
import { t, tFmt } from "../i18n";
import type { Playlist } from "../types";

interface Props {
  playlist: Playlist;
  onConfirm: (withTracks: boolean) => void;
  onCancel: () => void;
}

/** Delete confirmation; deleting the tracks too is opt-in. */
export function DeletePlaylistModal({ playlist, onConfirm, onCancel }: Props) {
  const [withTracks, setWithTracks] = useState(false);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") onCancel(); };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onCancel]);

  return (
    <div className="modal-overlay" onClick={onCancel}>
      <div
        className="modal-box"
        role="dialog"
        aria-modal="true"
        onClick={(e) => e.stopPropagation()}
      >
        <h2>{tFmt("history.confirmDeletePlaylist", { name: playlist.name })}</h2>
        <p>
          {withTracks
            ? t("history.deletePlaylistTracksHint")
            : t("history.deletePlaylistKeepHint")}
        </p>
        <label className="modal-check">
          <input
            type="checkbox"
            checked={withTracks}
            onChange={(e) => setWithTracks(e.target.checked)}
          />
          {t("history.deletePlaylistTracks")}
        </label>
        <div className="modal-actions">
          <button className="btn btn-outline btn-sm" onClick={onCancel} autoFocus>
            {t("history.cancel")}
          </button>
          <button className="btn btn-sm" onClick={() => onConfirm(withTracks)}>
            {t("history.delete")}
          </button>
        </div>
      </div>
    </div>
  );
}
