import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { ConfirmView } from "@/bindings";
import "./RelayConfirm.css";

/** A card that was just swapped in ignores Send this long, so a click aimed at
 *  the previous one cannot land on it. */
export const CONFIRM_ARM_MS = 600;

/** One Claude Code call the model made, as `assistant-relay-calls` sends it. */
interface RelayCall {
  tool: string;
  session: string;
  task: string;
}

/** The two IPC calls the card makes; tests stand in for both. */
export interface RelayBackend {
  invoke: <T>(command: string, args?: Record<string, unknown>) => Promise<T>;
  listen: <T>(
    event: string,
    handler: (event: { payload: T }) => void,
  ) => Promise<() => void>;
}

const BACKEND: RelayBackend = {
  invoke: (command, args) => invoke(command, args),
  listen: (event, handler) => listen(event, handler),
};

const TITLES = {
  send: "assistant.relayConfirm.titleSend",
  replace: "assistant.relayConfirm.titleReplace",
  open: "assistant.relayConfirm.titleOpen",
} as const;

/** The backend takes no spoken yes for more than this (`confirm.rs`). */
const speakable = (task: string) =>
  [...task].length <= 300 && task.split("\n").length <= 6;

/** Whether nothing of the task is still below the fold. */
const atEnd = (box: HTMLElement) =>
  box.scrollTop + box.clientHeight >= box.scrollHeight - 2;

export interface RelayConfirmProps {
  /** A live call also takes a spoken answer. */
  spoken: boolean;
  /** Which edge of the window the assistant is drawn against. */
  align: "top" | "bottom";
  backend?: RelayBackend;
}

/**
 * What Claude Code has been asked to do, and the operator's decision when the
 * turn that asked had read something the operator did not say. The backend
 * holds the exact text; Send hands back what is on screen so it can be checked.
 */
export function RelayConfirm({
  spoken,
  align,
  backend = BACKEND,
}: RelayConfirmProps) {
  const { t } = useTranslation();
  const [view, setView] = useState<ConfirmView | null>(null);
  const [calls, setCalls] = useState<RelayCall[]>([]);
  const [armed, setArmed] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // The id whose whole task has been on screen.
  const [read, setRead] = useState<number | null>(null);
  const exact = useRef<HTMLPreElement>(null);

  useEffect(() => {
    let live = true;
    let heard = false;
    const unlisten = [
      backend.listen<ConfirmView | null>("claude-relay-confirm", (e) => {
        heard = true;
        setView(e.payload);
      }),
      backend.listen<RelayCall[]>("assistant-relay-calls", (e) =>
        setCalls(e.payload),
      ),
      // A new question makes the previous turn's list old news.
      backend.listen<string>("assistant-state", (e) => {
        if (e.payload === "listening" || e.payload === "transcribing")
          setCalls([]);
      }),
    ];
    // A card raised before this window was listening.
    void backend
      .invoke<ConfirmView | null>("claude_relay_pending_confirm")
      .then((pending) => {
        if (live && !heard && pending) setView(pending);
      })
      .catch(() => {});
    return () => {
      live = false;
      for (const stop of unlisten) void stop.then((off) => off());
    };
  }, [backend]);

  const id = view?.id;
  useEffect(() => {
    setArmed(false);
    setError(null);
    if (id === undefined) return;
    const timer = setTimeout(() => setArmed(true), CONFIRM_ARM_MS);
    return () => clearTimeout(timer);
  }, [id]);

  useLayoutEffect(() => {
    if (id === undefined) return;
    const box = exact.current;
    if (box) box.scrollTop = 0;
    setRead(!box || atEnd(box) ? id : null);
  }, [id]);

  const send = useCallback(async () => {
    if (!view) return;
    try {
      await backend.invoke("claude_relay_confirm", {
        id: view.id,
        task: view.task,
      });
    } catch (cause) {
      setError(String(cause));
    }
  }, [backend, view]);

  const cancel = useCallback(() => {
    if (!view) return;
    void backend
      .invoke("claude_relay_cancel_confirm", { id: view.id })
      .catch((cause) => setError(String(cause)));
  }, [backend, view]);

  if (!view && calls.length === 0 && !error) return null;

  return (
    <div className="relay-layer" data-align={align}>
      {calls.length > 0 && (
        <div className="relay-card" data-hit-surface role="status">
          <div className="relay-head">
            <span>{t("assistant.relayConfirm.calls")}</span>
            <button
              type="button"
              className="relay-button"
              onClick={() => setCalls([])}
            >
              {t("assistant.relayConfirm.dismiss")}
            </button>
          </div>
          <ul className="relay-calls">
            {calls.map((call, index) => (
              <li key={index}>
                <strong>{call.session}</strong>
                <span className="relay-task">{call.task}</span>
              </li>
            ))}
          </ul>
        </div>
      )}
      {view && (
        <div
          className="relay-card"
          data-hit-surface
          role="alertdialog"
          aria-label={t(TITLES[view.kind])}
        >
          <div className="relay-head">{t(TITLES[view.kind])}</div>
          <div className="relay-target">{view.target}</div>
          <pre
            ref={exact}
            className="relay-task relay-exact"
            tabIndex={0}
            onScroll={(e) => {
              if (atEnd(e.currentTarget)) setRead(view.id);
            }}
          >
            {view.task}
          </pre>
          {view.resume && (
            <p className="relay-note">{t("assistant.relayConfirm.resume")}</p>
          )}
          {read !== view.id && (
            <p className="relay-note">{t("assistant.relayConfirm.more")}</p>
          )}
          <p className="relay-note">
            {t("assistant.relayConfirm.why")}
            {spoken &&
              speakable(view.task) &&
              ` ${t("assistant.relayConfirm.spoken")}`}
          </p>
          <div className="relay-actions">
            <button type="button" className="relay-button" onClick={cancel}>
              {t("assistant.relayConfirm.cancel")}
            </button>
            <button
              type="button"
              className="relay-button primary"
              disabled={!armed || read !== view.id}
              onClick={() => void send()}
            >
              {t("assistant.relayConfirm.send")}
            </button>
          </div>
        </div>
      )}
      {error && (
        <div className="relay-card relay-note" data-hit-surface role="alert">
          {error}
        </div>
      )}
    </div>
  );
}
