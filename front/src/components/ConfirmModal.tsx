import { useId, useLayoutEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { t, tFmt } from "../i18n";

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

interface Pending {
  key: string;
  params: Record<string, string | number>;
  confirmLabel: string;
  resolve: (ok: boolean) => void;
}

/** Awaitable confirm titled by `key`, explained by `key + "Hint"`; render the returned element. */
export function useConfirm() {
  const [pending, setPending] = useState<Pending | null>(null);

  const confirm = (key: string, params: Pending["params"], confirmLabel: string) =>
    new Promise<boolean>((resolve) =>
      setPending((prev) => {
        prev?.resolve(false);
        return { key, params, confirmLabel, resolve };
      }),
    );

  const settle = (ok: boolean) => {
    pending?.resolve(ok);
    setPending(null);
  };

  const dialog = pending && (
    <ConfirmModal
      title={tFmt(pending.key, pending.params)}
      confirmLabel={pending.confirmLabel}
      onConfirm={() => settle(true)}
      onCancel={() => settle(false)}
    >
      <p>{t(`${pending.key}Hint`)}</p>
    </ConfirmModal>
  );

  return [dialog, confirm] as const;
}
