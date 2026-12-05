import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";
import { ask } from "@tauri-apps/plugin-dialog";
import { formatBytes } from "../format";
import type { Settings, SystemStatus } from "../types";

interface Props {
  status: SystemStatus | null;
  onStatusChange: () => void;
}

/**
 * Settings.
 *
 * The API key is write-only from here: it is saved into the Keychain and never read back
 * into the interface. There is no field showing the current key because there is no code
 * path that could fill one in.
 */
export function SettingsPane({ status, onStatusChange }: Props) {
  const [settings, setSettings] = useState<Settings | null>(null);
  const [draftKey, setDraftKey] = useState("");
  const [draftName, setDraftName] = useState("");
  // Set once from the loaded settings and then left alone, so typing is not fought by a
  // reload landing mid-edit.
  const [, setNameLoaded] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const loaded = await invoke<Settings>("settings");
      setSettings(loaded);
      setNameLoaded((already) => {
        if (!already) setDraftName(loaded.speaker_name);
        return true;
      });
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const save = async () => {
    setError(null);
    setMessage(null);
    try {
      await invoke(
        settings?.provider === "gemini" ? "save_gemini_key" : "save_api_key",
        { key: draftKey },
      );
      // Clear immediately: the key should not linger in a React state tree or in the
      // DOM any longer than the moment it takes to hand it over.
      setDraftKey("");
      setMessage("Saved to your Keychain.");
      await load();
      onStatusChange();
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
    }
  };

  const clear = async () => {
    setError(null);
    setMessage(null);
    try {
      await invoke(settings?.provider === "gemini" ? "clear_gemini_key" : "clear_api_key");
      setMessage("Removed. Summaries are off; everything else still works.");
      await load();
      onStatusChange();
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
    }
  };

  return (
    <>
      <div className="detail-header">
        <h1 style={{ padding: "2px 0" }}>Settings</h1>
        <div className="detail-meta">
          <span>Everything stays on this machine.</span>
        </div>
        <div style={{ height: 14 }} />
      </div>

      <div className="detail-body" style={{ maxWidth: 700 }}>
        <section style={{ marginBottom: 28 }}>
          <h2>Summaries</h2>
          <p className="muted small" style={{ marginTop: 4 }}>
            Hearsay works fully without a key: it records, transcribes on this machine,
            searches, and plays back. A key adds AI titles and summaries, and is the only
            thing that ever sends text off this machine — when you ask for a summary, and
            not otherwise.
          </p>

          <div className="panel" style={{ marginTop: 12 }}>
            <div className="row" style={{ marginBottom: 10 }}>
              <strong>Call me</strong>
              <span className="spacer" />
              <input
                className="search-input"
                style={{ maxWidth: 220 }}
                type="text"
                autoComplete="off"
                spellCheck={false}
                placeholder="You"
                value={draftName}
                onChange={(changed) => setDraftName(changed.target.value)}
                onBlur={async () => {
                  if (draftName === (settings?.speaker_name ?? "")) return;
                  try {
                    await invoke("set_speaker_name", { name: draftName });
                    await load();
                  } catch (problem) {
                    setError(String((problem as { message?: string })?.message ?? problem));
                  }
                }}
              />
            </div>
            <p className="muted small" style={{ marginTop: 0, marginBottom: 14 }}>
              Summaries and action items will use this name instead of &ldquo;you&rdquo;.
              Leave it empty to keep &ldquo;you&rdquo;.
            </p>

            <div className="row" style={{ marginBottom: 10 }}>
              <strong>Summaries are written by</strong>
              <span className="spacer" />
              <div className="mode-toggle" style={{ background: "var(--shellstone)" }}>
                {(["anthropic", "gemini"] as const).map((name) => (
                  <button
                    key={name}
                    type="button"
                    className={`mode-option${settings?.provider === name ? " selected" : ""}`}
                    style={{ color: settings?.provider === name ? undefined : "var(--royal)" }}
                    onClick={async () => {
                      await invoke("set_summary_provider", { provider: name });
                      await load();
                    }}
                  >
                    {name === "anthropic" ? "Claude" : "Gemini"}
                  </button>
                ))}
              </div>
            </div>

            <div className="row">
              <input
                className="search-input"
                type="password"
                autoComplete="off"
                spellCheck={false}
                placeholder={
                  settings?.provider === "gemini"
                    ? settings?.has_gemini_key
                      ? "Replace the stored Gemini key"
                      : "AIza…"
                    : settings?.has_api_key
                      ? "Replace the stored Claude key"
                      : "sk-ant-…"
                }
                value={draftKey}
                onChange={(changed) => setDraftKey(changed.target.value)}
              />
              <button
                type="button"
                className="button primary"
                disabled={!draftKey.trim()}
                onClick={save}
              >
                Save
              </button>
              {(settings?.provider === "gemini" ? settings?.has_gemini_key : settings?.has_api_key) ? (
                <button type="button" className="button destructive" onClick={clear}>
                  Remove
                </button>
              ) : null}
            </div>

            <p className="small muted" style={{ margin: "8px 0 0" }}>
              {settings?.provider === "gemini"
                ? settings?.has_gemini_key
                  ? "Gemini key stored in your Keychain."
                  : "No Gemini key yet."
                : settings?.has_api_key
                  ? "Claude key stored in your Keychain."
                  : "No Claude key yet."}
            </p>

            {message ? (
              <p className="small muted" style={{ margin: "8px 0 0" }}>
                {message}
              </p>
            ) : null}
            {error ? (
              <p className="small" style={{ margin: "8px 0 0", color: "var(--danger)" }}>
                {error}
              </p>
            ) : null}

            <p className="small muted" style={{ margin: "10px 0 0" }}>
              Keys are stored in the macOS Keychain, never in a file or in the database.{" "}
              <button
                type="button"
                className="link"
                onClick={() =>
                  void openUrl(
                    settings?.provider === "gemini"
                      ? "https://aistudio.google.com/apikey"
                      : "https://console.anthropic.com/settings/keys",
                  )
                }
              >
                Get a {settings?.provider === "gemini" ? "Gemini" : "Claude"} key
              </button>
            </p>
          </div>
        </section>

        <section style={{ marginBottom: 28 }}>
          <h2>Capture</h2>
          <div className="panel" style={{ marginTop: 12 }}>
            <CheckRow
              label="Audio helper"
              ok={status?.helper_available ?? false}
              okText="Built and ready"
              badText="Missing — run ./helper/build.sh"
            />
            <CheckRow
              label="System audio permission"
              ok={status?.audio_permission ?? false}
              okText="Granted"
              badText="Not granted — recordings would be silent"
            />
            <CheckRow
              label="Transcription"
              ok={settings?.transcription_available ?? false}
              okText="Installed"
              badText="Not set up — run ./python/setup_venv.sh"
            />
          </div>
          <CaptureProbe />
        </section>

        <section style={{ marginBottom: 28 }}>
          <h2>Calendar</h2>
          <p className="muted small" style={{ marginTop: 4 }}>
            Optional. Connecting Google Calendar lets Hearsay name recordings after the
            meeting they belong to and offer to start recording when one begins. It is
            read-only and reads titles and times only — nothing is ever uploaded, and no
            recording, transcript or summary is sent to Google.
          </p>
          <CalendarSection />
        </section>

        <section style={{ marginBottom: 28 }}>
          <h2>Backup</h2>
          <p className="muted small" style={{ marginTop: 4 }}>
            Optional. Connecting Google Drive lets Hearsay back up each recording's audio
            and transcript to your own Drive once it is transcribed. Hearsay can see only
            the files it creates there, nothing else in your Drive.
          </p>
          <DriveSection />
          <FreeUpSpace />
        </section>

        <section>
          <h2>On disk</h2>
          <div className="panel" style={{ marginTop: 12 }}>
            <PathRow label="Recordings" path={settings?.recordings_dir} />
            <PathRow label="Database" path={settings?.data_dir} />
            <PathRow label="Speech models" path={settings?.models_dir} />
          </div>
        </section>
      </div>
    </>
  );
}

/**
 * Connecting the calendar.
 *
 * Hearsay ships no OAuth client of its own — embedding one would route every user's
 * calendar access through credentials they do not control. The user creates a Desktop
 * client in Google Cloud Console and pastes it here; it is stored in the Keychain.
 */
function CalendarSection() {
  const [connected, setConnected] = useState(false);
  const [clientId, setClientId] = useState("");
  const [clientSecret, setClientSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  const [failure, setFailure] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const status = await invoke<{ connected: boolean }>("calendar_status");
      setConnected(status.connected);
    } catch {
      setConnected(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const connect = async () => {
    setBusy(true);
    setFailure(null);
    setNote("A browser window has opened. Finish signing in to Google there.");
    try {
      await invoke("connect_calendar", { clientId, clientSecret });
      setClientId("");
      setClientSecret("");
      setNote("Connected. Hearsay can read your calendar; it cannot change it.");
      await load();
    } catch (problem) {
      setNote(null);
      setFailure(String((problem as { message?: string })?.message ?? problem));
    } finally {
      setBusy(false);
    }
  };

  const disconnect = async () => {
    try {
      await invoke("disconnect_calendar");
      setNote("Disconnected. Revoke Hearsay in your Google account to remove it there too.");
      await load();
    } catch (problem) {
      setFailure(String((problem as { message?: string })?.message ?? problem));
    }
  };

  return (
    <div className="panel" style={{ marginTop: 12 }}>
      <div className="row" style={{ marginBottom: 10 }}>
        <strong>Google Calendar</strong>
        <span className="spacer" />
        <span className="small muted">{connected ? "Connected, read-only" : "Not connected"}</span>
      </div>

      {connected ? (
        <button type="button" className="button destructive" onClick={disconnect}>
          Disconnect
        </button>
      ) : (
        <>
          <p className="small muted" style={{ margin: "0 0 4px" }}>
            Google needs you to create your own credentials. Hearsay ships none of its
            own, so your calendar access runs through a client you control and can revoke
            at any time. Takes about five minutes, once.
          </p>

          <ol className="steps">
            <li>
              <span>
                <strong>Create a project.</strong> Sign in with the account whose calendar
                you want to read, then use the project dropdown at the top left → New
                project. Name it anything.
                <button
                  type="button"
                  className="link step-note"
                  onClick={() => void openUrl("https://console.cloud.google.com/projectcreate")}
                >
                  Open project creation →
                </button>
              </span>
            </li>
            <li>
              <span>
                <strong>Enable the Google Calendar API</strong> and click Enable.
                <button
                  type="button"
                  className="link step-note"
                  onClick={() =>
                    void openUrl(
                      "https://console.cloud.google.com/apis/library/calendar-json.googleapis.com",
                    )
                  }
                >
                  Open the Calendar API page →
                </button>
              </span>
            </li>
            <li>
              <span>
                <strong>Set up the consent screen.</strong> Choose <em>External</em>, fill
                in a name and your email, and add your own address under Test users. You
                can skip the scopes step — Hearsay asks for what it needs at sign-in.
                <button
                  type="button"
                  className="link step-note"
                  onClick={() => void openUrl("https://console.cloud.google.com/auth/overview")}
                >
                  Open the consent screen →
                </button>
              </span>
            </li>
            <li>
              <span>
                <strong>Publish the app</strong> on that same screen.
                <span className="step-note">
                  This matters: while the status is “Testing”, Google expires the
                  connection after 7 days and you would have to reconnect every week.
                  Publishing stops that. Google will warn that the app is unverified when
                  you sign in — click Advanced, then “Go to Hearsay (unsafe)”. The warning
                  is about strangers trusting your app; you are the only person who will
                  ever use it.
                </span>
              </span>
            </li>
            <li>
              <span>
                <strong>Create the credential.</strong> Credentials → Create credentials →
                OAuth client ID → application type <strong>Desktop app</strong>. Copy the
                client ID and client secret into the fields below.
                <button
                  type="button"
                  className="link step-note"
                  onClick={() => void openUrl("https://console.cloud.google.com/apis/credentials")}
                >
                  Open Credentials →
                </button>
              </span>
            </li>
          </ol>

          <p className="callout">
            You do <strong>not</strong> need to configure a redirect URI. Desktop clients
            accept <code>127.0.0.1</code> on any port, which is what Hearsay uses — it
            opens a local server on a random free port to catch the sign-in, so nothing
            passes through a URL bar. Both values go straight into your Keychain.
          </p>
          <div className="row" style={{ marginBottom: 8 }}>
            <input
              className="search-input"
              placeholder="Client ID"
              autoComplete="off"
              value={clientId}
              onChange={(changed) => setClientId(changed.target.value)}
            />
          </div>
          <div className="row">
            <input
              className="search-input"
              type="password"
              placeholder="Client secret"
              autoComplete="off"
              value={clientSecret}
              onChange={(changed) => setClientSecret(changed.target.value)}
            />
            <button
              type="button"
              className="button primary"
              disabled={busy || !clientId.trim() || !clientSecret.trim()}
              onClick={connect}
            >
              {busy ? "Waiting…" : "Connect"}
            </button>
          </div>
        </>
      )}

      {note ? (
        <p className="small muted" style={{ margin: "8px 0 0" }}>
          {note}
        </p>
      ) : null}
      {failure ? (
        <p className="small" style={{ margin: "8px 0 0", color: "var(--danger)" }}>
          {failure}
        </p>
      ) : null}
    </div>
  );
}

/**
 * Connecting Google Drive for backup.
 *
 * Reuses the calendar's OAuth client when there is one, so connecting is a single press:
 * the client only identifies the user's Google Cloud project, and this connection still
 * asks for its own, narrower scope. The secret never comes to the frontend — an empty
 * pair of fields tells the backend to use the one on file.
 */
function DriveSection() {
  const [status, setStatus] = useState<{
    connected: boolean;
    account: string | null;
    has_saved_client: boolean;
  } | null>(null);
  const [clientId, setClientId] = useState("");
  const [clientSecret, setClientSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  const [failure, setFailure] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      setStatus(await invoke("drive_status"));
    } catch {
      setStatus(null);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const [autoSort, setAutoSort] = useState(true);

  useEffect(() => {
    void invoke<boolean>("backup_auto_sort").then(setAutoSort, () => undefined);
  }, []);

  const toggleSort = async (on: boolean) => {
    setAutoSort(on);
    try {
      await invoke("set_backup_auto_sort", { on });
    } catch (problem) {
      setAutoSort(!on);
      setFailure(String((problem as { message?: string })?.message ?? problem));
    }
  };

  const connect = async () => {
    setBusy(true);
    setFailure(null);
    setNote(
      "A browser window has opened. Sign in with the Google account you want backups in.",
    );
    try {
      const account = await invoke<string>("connect_drive", { clientId, clientSecret });
      setClientId("");
      setClientSecret("");
      setNote(`Connected as ${account}. Check that is the account you meant.`);
      await load();
    } catch (problem) {
      setNote(null);
      setFailure(String((problem as { message?: string })?.message ?? problem));
    } finally {
      setBusy(false);
    }
  };

  const disconnect = async () => {
    try {
      await invoke("disconnect_drive");
      setNote(
        "Disconnected. Your backups stay in Drive. Revoke Hearsay in your Google account to remove its access there too.",
      );
      await load();
    } catch (problem) {
      setFailure(String((problem as { message?: string })?.message ?? problem));
    }
  };

  const reuse = status?.has_saved_client ?? false;
  const typed = clientId.trim() !== "" && clientSecret.trim() !== "";

  return (
    <div className="panel" style={{ marginTop: 12 }}>
      <div className="row" style={{ marginBottom: 10 }}>
        <strong>Google Drive</strong>
        <span className="spacer" />
        <span className="small muted">
          {status?.connected
            ? `Connected${status.account ? ` as ${status.account}` : ""}`
            : "Not connected"}
        </span>
      </div>

      {status?.connected ? (
        <>
          <p className="small muted" style={{ margin: "0 0 10px" }}>
            Every recording made from now on is sent to <strong>Hearsay Backups</strong> in
            your Drive once it is transcribed — the transcript and the audio — and checked
            against what Drive stored. Each recording shows where it went.
          </p>
          <label className="row small" style={{ marginBottom: 12, gap: 8 }}>
            <input
              type="checkbox"
              checked={autoSort}
              onChange={(changed) => void toggleSort(changed.target.checked)}
            />
            <span>
              <strong>Sort backups automatically.</strong> Asks your summary provider for a
              folder and a clear name, from the transcript. Off, or with no API key, every
              backup goes to Unsorted under its own title.
            </span>
          </label>
          <button type="button" className="button destructive" onClick={disconnect}>
            Disconnect
          </button>
        </>
      ) : (
        <>
          <ol className="steps">
            <li>
              <span>
                <strong>Enable the Google Drive API</strong> in the same Google Cloud
                project{reuse ? " you set up for the calendar" : ""}, and click Enable.
                <button
                  type="button"
                  className="link step-note"
                  onClick={() =>
                    void openUrl(
                      "https://console.cloud.google.com/apis/library/drive.googleapis.com",
                    )
                  }
                >
                  Open the Drive API page →
                </button>
              </span>
            </li>
            <li>
              <span>
                <strong>Connect</strong>, and pick the account you want backups in when
                Google asks. If the consent screen is still in Testing, add that account
                under Test users first.
              </span>
            </li>
          </ol>

          {reuse ? (
            <p className="small muted" style={{ margin: "0 0 8px" }}>
              Uses the Google client already saved in your Keychain. To use a different
              one, paste it below.
            </p>
          ) : (
            <p className="small muted" style={{ margin: "0 0 8px" }}>
              Needs a Desktop OAuth client — the calendar setup above walks through
              making one.
            </p>
          )}
          <div className="row" style={{ marginBottom: 8 }}>
            <input
              className="search-input"
              placeholder={reuse ? "Client ID (optional)" : "Client ID"}
              autoComplete="off"
              value={clientId}
              onChange={(changed) => setClientId(changed.target.value)}
            />
          </div>
          <div className="row">
            <input
              className="search-input"
              type="password"
              placeholder={reuse ? "Client secret (optional)" : "Client secret"}
              autoComplete="off"
              value={clientSecret}
              onChange={(changed) => setClientSecret(changed.target.value)}
            />
            <button
              type="button"
              className="button primary"
              disabled={busy || (!reuse && !typed)}
              onClick={connect}
            >
              {busy ? "Waiting…" : "Connect"}
            </button>
          </div>
        </>
      )}

      {note ? (
        <p className="small muted" style={{ margin: "8px 0 0" }}>
          {note}
        </p>
      ) : null}
      {failure ? (
        <p className="small" style={{ margin: "8px 0 0", color: "var(--danger)" }}>
          {failure}
        </p>
      ) : null}
    </div>
  );
}

function CheckRow({
  label,
  ok,
  okText,
  badText,
}: {
  label: string;
  ok: boolean;
  okText: string;
  badText: string;
}) {
  return (
    <div className="row" style={{ padding: "5px 0" }}>
      <span style={{ minWidth: 190 }}>{label}</span>
      <span className="small" style={{ color: ok ? "var(--sapphire)" : "var(--danger)" }}>
        {ok ? okText : badText}
      </span>
    </div>
  );
}

function PathRow({ label, path }: { label: string; path?: string }) {
  return (
    <div className="row" style={{ padding: "5px 0", alignItems: "flex-start" }}>
      <span style={{ minWidth: 130 }}>{label}</span>
      <span className="small muted mono" style={{ wordBreak: "break-all" }}>
        {path ?? "—"}
      </span>
      {path ? (
        <>
          <span className="spacer" />
          <button
            type="button"
            className="button small"
            onClick={() => void openUrl(`file://${path}`)}
          >
            Open
          </button>
        </>
      ) : null}
    </div>
  );
}

/** What a probe found. Mirrors `ProbeReport` in `crates/hearsay-audio/src/helper.rs`. */
interface ProbeReport {
  verdict: string;
  diagnosis: string;
  coverage: number;
  audio_was_playing: boolean;
}

/**
 * Runs a real capture for a few seconds and says what came back.
 *
 * The permission row above can only say capture is *allowed*. This is the row that says
 * it *works* — the distinction that cost a whole interview, where the permission read as
 * granted for twenty-two minutes while the tap returned four notification chimes.
 *
 * Deliberately manual and deliberately explained. It opens a tap, so running it on a
 * timer would be capturing audio nobody asked to capture.
 */
function CaptureProbe() {
  const [running, setRunning] = useState(false);
  const [report, setReport] = useState<ProbeReport | null>(null);
  const [failure, setFailure] = useState<string | null>(null);

  const run = async () => {
    setRunning(true);
    setReport(null);
    setFailure(null);
    try {
      // System-wide, so the check does not depend on having picked the right app first —
      // picking the wrong one is among the things this is meant to catch.
      setReport(await invoke<ProbeReport>("probe_audio_capture", { pids: [], seconds: 4 }));
    } catch (error) {
      setFailure(String(error));
    } finally {
      setRunning(false);
    }
  };

  const percent =
    report && report.coverage >= 0 ? ` (${Math.round(report.coverage * 100)}% of the time)` : "";

  return (
    <div style={{ marginTop: 12 }}>
      <p className="muted small" style={{ marginBottom: 8 }}>
        Play the meeting audio, then check. A check against silence proves nothing, and
        will say so rather than passing.
      </p>
      <button type="button" className="button small" onClick={() => void run()} disabled={running}>
        {running ? "Listening for four seconds…" : "Check capture now"}
      </button>
      {failure && (
        <p className="banner problem" style={{ marginTop: 10 }}>
          The check could not run: {failure}
        </p>
      )}
      {report && (
        <p
          className={report.verdict === "capturing" ? "banner" : "banner problem"}
          style={{ marginTop: 10 }}
        >
          <strong>
            {report.verdict === "capturing"
              ? `Capturing${percent}.`
              : report.verdict === "intermittent"
                ? `Capturing only intermittently${percent}.`
                : report.verdict === "no_audio_playing"
                  ? "Nothing was playing."
                  : "Not capturing."}
          </strong>{" "}
          {report.diagnosis}
        </p>
      )}
    </div>
  );
}

type FreeableAudio = {
  event_id: number;
  title: string;
  started_at: string;
  bytes: number;
  folder: string;
  backed_up_at: string | null;
};

type FreedSpace = {
  deleted: number[];
  bytes: number;
  skipped: { event_id: number; reason: string }[];
};

/**
 * Deleting audio from this Mac that is safely in Drive (§8f).
 *
 * Lists only recordings whose audio Drive confirmed at upload, and the user ticks which
 * go — nothing is ticked to start with, and nothing here runs by itself. Each one is
 * checked against Drive again at the moment of deletion; one that fails is kept and
 * listed with the reason. Transcripts and summaries always stay.
 */
function FreeUpSpace() {
  const [items, setItems] = useState<FreeableAudio[] | null>(null);
  const [chosen, setChosen] = useState<Set<number>>(new Set());
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<FreedSpace | null>(null);
  const [failure, setFailure] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      setItems(await invoke<FreeableAudio[]>("freeable_audio"));
    } catch {
      setItems(null);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  if (!items) return null;

  const total = items.reduce((sum, item) => sum + item.bytes, 0);
  const selected = items.filter((item) => chosen.has(item.event_id));
  const selectedBytes = selected.reduce((sum, item) => sum + item.bytes, 0);
  const titleOf = (id: number) => items.find((item) => item.event_id === id)?.title ?? `#${id}`;

  const toggle = (id: number) =>
    setChosen((now) => {
      const next = new Set(now);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  const free = async () => {
    const confirmed = await ask(
      `Delete the audio of ${selected.length} recording${selected.length === 1 ? "" : "s"} from this Mac, freeing ${formatBytes(selectedBytes)}?\n\nEach is checked against its copy in Google Drive first. Transcripts and summaries stay here.`,
      { title: "Free up space", kind: "warning", okLabel: "Delete audio", cancelLabel: "Keep" },
    );
    if (!confirmed) return;
    setBusy(true);
    setFailure(null);
    setResult(null);
    try {
      const freed = await invoke<FreedSpace>("free_up_space", {
        eventIds: selected.map((item) => item.event_id),
      });
      setResult(freed);
      setChosen(new Set());
      await load();
    } catch (problem) {
      setFailure(String((problem as { message?: string })?.message ?? problem));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="panel" style={{ marginTop: 12 }}>
      <div className="row" style={{ marginBottom: 6 }}>
        <strong>Free up space</strong>
        <span className="spacer" />
        <span className="small muted">
          {items.length === 0
            ? "Nothing to free"
            : `${items.length} backed up · ${formatBytes(total)} on this Mac`}
        </span>
      </div>
      <p className="small muted" style={{ margin: "0 0 10px" }}>
        Recordings whose audio is in your Drive. Tick the ones to delete from this Mac;
        the transcript and summary stay, and the audio stays in Drive.
      </p>

      {items.length > 0 ? (
        <>
          <div className="row small" style={{ marginBottom: 6 }}>
            <button
              type="button"
              className="link"
              onClick={() =>
                setChosen(
                  selected.length === items.length
                    ? new Set()
                    : new Set(items.map((item) => item.event_id)),
                )
              }
            >
              {selected.length === items.length ? "Select none" : "Select all"}
            </button>
          </div>
          <div className="free-list">
            {items.map((item) => (
              <label key={item.event_id} className="row small free-row">
                <input
                  type="checkbox"
                  checked={chosen.has(item.event_id)}
                  onChange={() => toggle(item.event_id)}
                />
                <span className="free-title">
                  {item.title}
                  <span className="muted">
                    {" · "}
                    {new Date(item.started_at).toLocaleDateString(undefined, {
                      month: "short",
                      day: "numeric",
                      year: "numeric",
                    })}
                    {" · "}
                    {item.folder}
                  </span>
                </span>
                <span className="spacer" />
                <span className="muted">{formatBytes(item.bytes)}</span>
              </label>
            ))}
          </div>
          <div className="row" style={{ marginTop: 10 }}>
            <button
              type="button"
              className="button destructive"
              disabled={busy || selected.length === 0}
              onClick={free}
            >
              {busy
                ? "Checking Drive…"
                : selected.length === 0
                  ? "Delete audio"
                  : `Delete audio of ${selected.length} · ${formatBytes(selectedBytes)}`}
            </button>
          </div>
        </>
      ) : null}

      {result ? (
        <div className="small" style={{ marginTop: 8 }}>
          <p className="muted" style={{ margin: 0 }}>
            Freed {formatBytes(result.bytes)} from {result.deleted.length} recording
            {result.deleted.length === 1 ? "" : "s"}.
          </p>
          {result.skipped.map((skip) => (
            <p key={skip.event_id} style={{ margin: "4px 0 0", color: "var(--danger)" }}>
              Kept “{titleOf(skip.event_id)}”: {skip.reason}
            </p>
          ))}
        </div>
      ) : null}
      {failure ? (
        <p className="small" style={{ margin: "8px 0 0", color: "var(--danger)" }}>
          {failure}
        </p>
      ) : null}
    </div>
  );
}
