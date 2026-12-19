import { useState } from "react";
import { t, tFmt } from "../i18n";
import type { Playlist } from "../types";
import { ConfirmModal } from "./ConfirmModal";

interface Props {
  playlist: Playlist;
  onConfirm: (withTracks: boolean) => void;
  onCancel: () => void;
}

/** Delete confirmation; deleting the tracks too is opt-in. */
export function DeletePlaylistModal({ playlist, onConfirm, onCancel }: Props) {
  const [withTracks, setWithTracks] = useState(false);

  return (
    <ConfirmModal
      title={tFmt("history.confirmDeletePlaylist", { name: playlist.name })}
      confirmLabel={t("history.delete")}
      onConfirm={() => onConfirm(withTracks)}
      onCancel={onCancel}
    >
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
    </ConfirmModal>
  );
}
