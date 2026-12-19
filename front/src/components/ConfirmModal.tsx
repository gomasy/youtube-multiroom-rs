import { useId, useLayoutEffect, useRef } from "react";
import type { ReactNode } from "react";
import { t } from "../i18n";

interface Props {
  title: string;
  children?: ReactNode;
  confirmLabel: string;
  onConfirm: () => void;
  onCancel: () => void;
}

/** Modal <dialog>: the page behind is inert, Escape cancels, Cancel has focus. */
export function ConfirmModal({ title, children, confirmLabel, onConfirm, onCancel }: Props) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const titleId = useId();

  useLayoutEffect(() => {
    dialogRef.current?.showModal();
    cancelRef.current?.focus();
  }, []);

  return (
    <dialog
      ref={dialogRef}
      className="modal-overlay"
      aria-labelledby={titleId}
      onCancel={(e) => { e.preventDefault(); onCancel(); }}
      onClick={(e) => { if (e.target === e.currentTarget) onCancel(); }}
    >
      <div className="modal-box">
        <h2 id={titleId}>{title}</h2>
        {children}
        <div className="modal-actions">
          <button ref={cancelRef} className="btn btn-outline btn-sm" onClick={onCancel}>
            {t("common.cancel")}
          </button>
          <button className="btn btn-sm" onClick={onConfirm}>
            {confirmLabel}
          </button>
        </div>
      </div>
    </dialog>
  );
}
