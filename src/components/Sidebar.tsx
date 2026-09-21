import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  isPermissionGranted,
  requestPermission,
  sendNotification,
} from "@tauri-apps/plugin-notification";
import { formatClock } from "../format";
import type { AudibleApp, HearsayEvent, Mode, SystemStatus, View } from "../types";

/** Bar height limits. Below the minimum the controls collide; above the maximum the bar
 *  starts eating the recordings list for no benefit. */
const BAR_MIN = 64;
const BAR_MAX = 160;
const BAR_DEFAULT = 132;

interface LiveStatus {
  recording: boolean;
  event_id: number | null;
  mode: Mode | null;
  elapsed_ms: number;
  frames_written: number;
  peak: number;
  mic_peak: number;
  system_peak: number;
  has_audio: boolean;
  has_mic_audio: boolean;
  silent_while_audio_playing: boolean;
  others_playing: string[];
  system_silent_seconds: number;
  mic_silent_seconds: number;
  system_stalled_seconds: number;
  mic_stalled_seconds: number;
  microphone_lost: boolean;
  muted: boolean;
  system_audio_lost: boolean;
  echo: { lag_ms: number; correlation: number } | null;
  dropped_ms: number;
  losing_audio: boolean;
}

interface Props {
  mode: Mode;
  onModeChange: (mode: Mode) => void;
  status: SystemStatus | null;
  onRecorded: (eventId: number) => void;
  onStatusChange: () => void;
  view: View;
  onViewChange: (view: View) => void;
}

/**
 * Pane one. Royal, always visible, and the only place recording is controlled from.
 *
 * Gold appears here and only here: on the start button, the live dot, and the mode badge
 * while a session runs. That is what makes a glance at this pane a reliable answer to
 * "is it recording right now?".
 */
export function Sidebar({ mode, onModeChange, status, onRecorded, view, onViewChange }: Props) {
  const [live, setLive] = useState<LiveStatus | null>(null);
  const [apps, setApps] = useState<AudibleApp[]>([]);
  const [selectedApp, setSelectedApp] = useState<string>("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [mute, setMute] = useState<{ muted: boolean; applicable: boolean }>({
    muted: false,
    applicable: false,
  });
  const pollRef = useRef<number | null>(null);

  const recording = live?.recording ?? false;

  const poll = useCallback(async () => {
    try {
      setLive(await invoke<LiveStatus>("recording_status"));
    } catch (problem) {
      console.error("could not read recording status", problem);
    }
  }, []);

  // Poll only while recording. There is nothing to watch when idle, and a background
  // timer that never stops is a battery cost for no information.
  useEffect(() => {
    void poll();
    if (!recording) {
      if (pollRef.current !== null) {
        window.clearInterval(pollRef.current);
        pollRef.current = null;
      }
      return;
    }
    pollRef.current = window.setInterval(() => void poll(), 500);
    return () => {
      if (pollRef.current !== null) window.clearInterval(pollRef.current);
      pollRef.current = null;
    };
  }, [recording, poll]);

  // The mute hotkey works while Hearsay is in the background, so mute state arrives as
  // an event rather than only from clicks in this window.
  useEffect(() => {
    const unlisten = listen<{ muted: boolean; applicable: boolean }>("mute", (message) =>
      setMute(message.payload),
    );
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, []);

  // Keyed on the mode as well as on whether a recording is running: whether muting and
  // the scrub apply at all depends on a microphone being open, and §4 lets that change
  // mid-recording. Keyed on `recording` alone, a session switched up to conversation
  // kept its controls hidden until the hotkey happened to fire, and one switched back
  // down went on offering a mute for a device that had been closed.
  const liveMode = live?.mode ?? null;
  useEffect(() => {
    if (!recording) {
      setMute({ muted: false, applicable: false });
      return;
    }
    void invoke<{ muted: boolean; applicable: boolean }>("mute_state")
      .then(setMute)
      .catch(() => undefined);
  }, [recording, liveMode]);

  const [scrubbed, setScrubbed] = useState<string | null>(null);
  const [meeting, setMeeting] = useState<{ id: string; title: string } | null>(null);
  const [dismissedSilence, setDismissedSilence] = useState(false);
  const [silentResult, setSilentResult] = useState<{
    share: number;
    entirely: boolean;
  } | null>(null);
  // At most one desktop notification of each kind per recording. The conditions behind
  // them can lift and return — a tap goes quiet whenever the meeting pauses — and a
  // notification that arrives on every pause is one the user turns off, taking the
  // occasion that actually mattered with it.
  const warnedRef = useRef<{ quiet: boolean; fault: boolean }>({
    quiet: false,
    fault: false,
  });

  // Bar height is the user's to set. Persisted, because re-adjusting it on every launch
  // would make it a fidget rather than a preference.
  const [barHeight, setBarHeight] = useState<number>(() => {
    const saved = Number(window.localStorage.getItem("hearsay.barHeight"));
    return Number.isFinite(saved) && saved >= BAR_MIN && saved <= BAR_MAX ? saved : BAR_DEFAULT;
  });

  useEffect(() => {
    window.localStorage.setItem("hearsay.barHeight", String(barHeight));
  }, [barHeight]);

  // Drag the bottom edge. Listeners go on the window so the pointer can leave the
  // handle mid-drag without the resize sticking.
  const startResize = (event: React.PointerEvent) => {
    event.preventDefault();
    const startY = event.clientY;
    const startHeight = barHeight;

    const onMove = (move: PointerEvent) => {
      const next = Math.round(startHeight + (move.clientY - startY));
      setBarHeight(Math.min(BAR_MAX, Math.max(BAR_MIN, next)));
    };
    const onUp = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      document.body.style.cursor = "";
    };
    document.body.style.cursor = "ns-resize";
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
  };

  // Type and spacing scale with the bar, measured from a fixed reference so shrinking
  // it shrinks the type as well. Well below the height ratio and clamped at both ends —
  // text that grew as fast as the bar would look absurd at full extension.
  const scale = Math.min(1.3, Math.max(0.88, 1 + (barHeight - 96) / 200));

  // Captions are the first thing to drop when the bar is short. Squeezing them in
  // makes every control feel cramped, and the toggle labels already say most of it.
  const showCaptions = barHeight >= 104;

  // The calendar offers; it never starts anything. A recorder that arms itself is one
  // the user cannot trust to be off.
  useEffect(() => {
    const unlisten = listen<{ id: string; title: string }>("calendar-arm", (message) =>
      setMeeting(message.payload),
    );
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, []);

  useEffect(() => {
    if (recording) setMeeting(null);
    else setDismissedSilence(false);
    warnedRef.current = { quiet: false, fault: false };
  }, [recording]);

  // Three different claims, in descending order of how sure Hearsay can be. They are
  // kept apart because they call for different words: reporting a guess as a certainty
  // trains people to ignore the certainty, and reporting a certainty as a guess wastes
  // the one chance to save the meeting.

  // Certain, for the microphone only, and the recorder's verdict rather than this pane's
  // guess at one. An open input device delivers buffers at a fixed rate whatever the room
  // is doing, so a count that has stopped moving means the device stopped — not that
  // nobody is talking. `mic_stalled_seconds` is the evidence behind that; reading it here
  // put the threshold in two places, and the one that mattered was the recorder's,
  // because it is what decides when the stretch is marked in the transcript.
  //
  // It also could not tell a fault from a press: the count climbed after a deliberate
  // switch down too, so closing your own microphone raised a banner saying it had failed.
  //
  // The same reasoning does not transfer to the tap, and must not be applied to it. A
  // process tap is driven by the tapped app's output: while that app is quiet it
  // delivers no buffers at all rather than buffers of zeros, so a stalled tap is the
  // ordinary state of any pause in a meeting. Alarming on it would fire every time
  // nobody spoke, which is the exact habit that teaches people to ignore the alarm.
  const micLost = recording && (live?.microphone_lost ?? false);

  // The tap's verdict has to come from the helper, the only party that checks whether
  // the target was provably playing while the tap returned zeros. This is the failure
  // that cost a whole interview, and until now it reached the UI and was never rendered.
  const tapSilentWhilePlaying = recording && (live?.silent_while_audio_playing ?? false);

  const stalledSource = micLost ? "mic" : tapSilentWhilePlaying ? "system" : null;

  // The wrong app is selected: this tap is silent and something else has the speakers.
  // Certain enough to interrupt for, and the only warning that would have caught the
  // recording that prompted all of this — every other check asks about the target, and
  // the target was the wrong one.
  const wrongSource = recording ? (live?.others_playing ?? []) : [];

  // A guess. A minute with nothing audible looks exactly like an empty room, so this
  // stays dismissible and never stops the recording on its own.
  const silentTooLong =
    recording && !dismissedSilence && (live?.system_silent_seconds ?? 0) > 60;

  const hardFault = stalledSource !== null || wrongSource.length > 0;

  // The window is usually behind the meeting app, so an in-window banner would go
  // unseen. Ask the system to surface it.
  useEffect(() => {
    if (!silentTooLong && !hardFault) return;
    const kind = hardFault ? "fault" : "quiet";
    if (warnedRef.current[kind]) return;
    warnedRef.current[kind] = true;
    const [title, body] = wrongSource.length > 0
      ? [
          "Hearsay may be recording the wrong app",
          `Nothing is coming from the app you picked, but ${wrongSource.join(", ")} is playing audio. Open Hearsay and start again with the right one.`,
        ]
      : hardFault
      ? [
          "Hearsay has stopped capturing",
          stalledSource === "mic"
            ? "Your microphone has stopped sending audio, so nothing you say is being recorded. System audio is still being captured, and the gap is marked in the transcript."
            : "The audio tap has stopped returning sound while the meeting is still playing. Nothing is being recorded.",
        ]
      : [
          "Hearsay has not heard anything",
          "A minute into this recording, no audio has been captured. Open Hearsay to stop it, or ignore this if the room is just quiet.",
        ];
    void (async () => {
      try {
        let allowed = await isPermissionGranted();
        if (!allowed) allowed = (await requestPermission()) === "granted";
        if (allowed) sendNotification({ title, body });
      } catch {
        // No notification permission is survivable — the in-window alert still shows.
      }
    })();
  }, [silentTooLong, hardFault, stalledSource, wrongSource]);

  // A recording that came back with nothing in it. The backend has always emitted this
  // and nothing ever listened, so the one moment the app could say "that meeting was not
  // recorded" — while it is still fresh enough to write down from memory — passed in
  // silence. Not auto-dismissed: this is the most important thing the app can say.
  useEffect(() => {
    const unlisten = listen<{ silent_share: number; entirely_silent: boolean }>(
      "recording-silent",
      (message) =>
        setSilentResult({
          share: message.payload.silent_share,
          entirely: message.payload.entirely_silent,
        }),
    );
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, []);

  useEffect(() => {
    if (!silentResult) return;
    void (async () => {
      try {
        let allowed = await isPermissionGranted();
        if (!allowed) allowed = (await requestPermission()) === "granted";
        if (allowed) {
          sendNotification({
            title: "That recording captured almost nothing",
            body: "Write down what you remember now — the audio is not there to go back to.",
          });
        }
      } catch {
        // The in-window notice still shows.
      }
    })();
  }, [silentResult]);

  // The scrub hotkey works while Hearsay is in the background, so confirmation has to
  // arrive by event. Silently erasing audio with no acknowledgement would leave the user
  // unsure whether it worked — exactly the wrong feeling for this feature.
  useEffect(() => {
    const unlisten = listen<{ erased_ms: number; window_seconds: number }>(
      "scrub",
      (message) => {
        const seconds = Math.round(message.payload.erased_ms / 1000);
        setScrubbed(
          seconds > 0
            ? `Erased the last ${seconds} second${seconds === 1 ? "" : "s"} of your microphone.`
            : "Nothing to erase yet.",
        );
        window.setTimeout(() => setScrubbed(null), 5000);
      },
    );
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, []);

  const scrub = async () => {
    try {
      await invoke("scrub_microphone");
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
    }
  };

  const toggleMute = async () => {
    try {
      setMute(await invoke<{ muted: boolean; applicable: boolean }>("toggle_mute"));
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
    }
  };

  const refreshApps = useCallback(async () => {
    try {
      setApps(await invoke<AudibleApp[]>("list_audible_apps"));
    } catch (problem) {
      console.error("could not list audible apps", problem);
    }
  }, []);

  // Polled only while idle. Each refresh spawns a helper process that initialises the
  // CoreAudio HAL, and the picked source is read once at `start` and never again — so
  // during a recording this is hundreds of processes (335 in one twenty-two minute
  // meeting) churning the very subsystem the live tap depends on, to refresh a list
  // nothing can act on. The list is refreshed once when the recording ends.
  useEffect(() => {
    void refreshApps();
    if (recording) return;
    const timer = window.setInterval(() => void refreshApps(), 4000);
    return () => window.clearInterval(timer);
  }, [refreshApps, recording]);

  const start = async () => {
    setBusy(true);
    setError(null);
    try {
      const chosen = apps.find((app) => app.key === selectedApp);
      const event = await invoke<HearsayEvent>("start_recording", {
        request: {
          mode,
          pids: chosen ? chosen.pids : [],
          source_name: chosen ? chosen.name : null,
        },
      });
      onRecorded(event.id);
      await poll();
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
    } finally {
      setBusy(false);
    }
  };

  /**
   * Changes mode. Before a recording starts that is just a setting; once one is running
   * it is a real change to what the machine is capturing, so it goes to the recorder.
   *
   * Both directions are reported rather than assumed. Going up can fail on the microphone
   * and leave the session where it was, so the toggle follows what actually happened
   * instead of what was asked for — a toggle that moves without the microphone moving
   * would be the worst thing on this bar to get wrong.
   */
  const changeMode = async (wanted: Mode) => {
    if (!recording) {
      onModeChange(wanted);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const next = await invoke<LiveStatus>("switch_mode", { mode: wanted });
      setLive(next);
      if (next.mode) onModeChange(next.mode);
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
      await poll();
    } finally {
      setBusy(false);
    }
  };

  /**
   * Matches the finished recording to the meeting it overlaps, and takes its title.
   *
   * Done here rather than at start because §11 matches by *greatest time overlap*,
   * requiring at least a quarter of the recording's duration — which only means anything
   * once the recording has a duration. Doing it before `onRecorded` so the list refresh
   * shows the meeting's name rather than the timestamp it was created with.
   *
   * A failure is logged and dropped. The calendar is optional and off until connected, so
   * for anyone who has never connected one this call cannot succeed and its failure is
   * not news. The recording itself is already safe on disk either way — nothing here is
   * load-bearing, it only improves the name.
   */
  const linkToCalendar = async (eventId: number) => {
    try {
      const title = await invoke<string | null>("link_to_calendar", { eventId });
      if (title) {
        console.info(`linked recording ${eventId} to “${title}”`);
      }
    } catch (problem) {
      console.warn("could not match the recording to a calendar event", problem);
    }
  };

  const stop = async () => {
    setBusy(true);
    setError(null);
    try {
      const event = await invoke<HearsayEvent>("stop_recording");
      await linkToCalendar(event.id);
      onRecorded(event.id);
      await poll();
    } catch (problem) {
      setError(String((problem as { message?: string })?.message ?? problem));
    } finally {
      setBusy(false);
    }
  };

  const blocked = !status?.helper_available || !status?.audio_permission;


  // The title bar is transparent, so this bar doubles as the window's drag handle and
  // holds the space the traffic lights sit in.
  /*
   * What the app has to say right now, in the order it matters.
   *
   * Assembled as a list rather than written inline in the markup so the strip below the
   * bar can be left out entirely when there is nothing to say — an empty strip would be
   * a band of royal under the bar that means nothing.
   *
   * Alerts come first. The notes below them are things to know; an alert is a thing to
   * act on, and burying one under three lines of advice about headphones would be the
   * wrong way round.
   */
  const notices: React.ReactNode[] = [];

  if (meeting && !recording) {
    notices.push(
      <div className="bar-prompt" key="meeting">
        <span>“{meeting.title}” is starting.</span>
        <button
          type="button"
          className="button primary small"
          onClick={() => {
            setMeeting(null);
            void start();
          }}
        >
          Record it
        </button>
        <button type="button" className="button small" onClick={() => setMeeting(null)}>
          Not now
        </button>
      </div>,
    );
  }

  // The certain fault comes first and is not dismissible: unlike a quiet room, there is
  // nothing here that turns out to be fine if you wait.
  if (recording && hardFault) {
    notices.push(
      <div className="bar-alert" key="stalled">
        <span>
          {wrongSource.length > 0
            ? `Nothing is coming from the app you picked, but ${wrongSource.join(", ")} is playing. This is probably recording the wrong app.`
            : stalledSource === "mic"
              ? "Your microphone has stopped — nothing you say is being recorded. The rest of the meeting still is, and the gap is marked in the transcript."
              : "Audio capture has stopped. The meeting is playing but nothing is reaching the file."}
        </span>
        <button type="button" className="button small" onClick={stop}>
          End recording
        </button>
      </div>,
    );
  }

  if (silentResult) {
    const percent = Math.round(silentResult.share * 100);
    notices.push(
      <div className="bar-alert" key="silent-result">
        <span>
          {silentResult.entirely
            ? "That recording is silent from beginning to end."
            : `That recording is ${percent}% silence — there is no meeting in it.`}{" "}
          Write down what you remember now.
        </span>
        <button
          type="button"
          className="button small"
          onClick={() => setSilentResult(null)}
        >
          Dismiss
        </button>
      </div>,
    );
  }

  if (recording && silentTooLong && !hardFault) {
    notices.push(
      <div className="bar-alert" key="silent">
        <span>Nothing heard for a minute.</span>
        <button type="button" className="button small" onClick={stop}>
          End recording
        </button>
        <button
          type="button"
          className="button small"
          onClick={() => setDismissedSilence(true)}
        >
          Keep going
        </button>
      </div>,
    );
  }

  // A switch to conversation has to take the tap down to open the microphone. It almost
  // always comes back; when it does not, the other half of the meeting is no longer being
  // recorded, and that cannot wait until playback to be discovered. An alert rather than
  // a note, because unlike the lines below this one is worth stopping for.
  if (recording && live?.system_audio_lost) {
    notices.push(
      <div className="bar-alert" key="system-audio-lost">
        <span>
          System audio did not come back after the switch. Only your microphone is being
          recorded.
        </span>
        <button type="button" className="button small" onClick={stop}>
          Stop and restart
        </button>
      </div>,
    );
  }

  if (error) {
    notices.push(
      <p className="bar-note" key="error">
        {error}
      </p>,
    );
  }

  if (recording && scrubbed) {
    notices.push(
      <p className="bar-note" key="scrubbed">
        {scrubbed}
      </p>,
    );
  }

  if (recording && mute.muted) {
    notices.push(
      <p className="bar-note" key="muted">
        Your microphone is writing silence. The other side is still being recorded, and
        the muted stretch is marked in the transcript.
      </p>,
    );
  }

  if (recording && live?.echo) {
    notices.push(
      <p className="bar-note" key="echo">
        The other side is coming back through your microphone. Headphones would keep the
        two voices apart in the transcript. Recording continues either way.
      </p>,
    );
  }

  // `has_audio` is the system tap alone, so on its own it says nothing about whether the
  // recording is silent: in conversation mode the microphone can be capturing the whole
  // meeting while the tap stays quiet, which is what a process tap does whenever the app
  // it follows is not playing. Warning then told the user their recording would be silent
  // while their own voice was reaching the file — and a warning that fires on a healthy
  // recording is one they learn to ignore. The claim is only true when *neither* channel
  // has produced anything.
  if (recording && live && !live.has_audio && !live.has_mic_audio && !hardFault) {
    notices.push(
      <p className="bar-note" key="no-audio">
        No audio captured yet. If this stays empty, the recording will be silent.
      </p>,
    );
  }

  // Dropped audio leaves no marker in the transcript — unlike a muted span, there is
  // nothing afterwards to say it happened. So it has to be said now, while the cause is
  // still on the machine and can be closed.
  if (recording && live?.losing_audio) {
    notices.push(
      <p className="bar-note" key="losing-audio">
        Losing audio — {Math.round(live.dropped_ms / 1000)}s has been dropped because this
        Mac cannot keep up. Quitting something heavy should stop it. The dropped stretches
        will simply be missing.
      </p>,
    );
  }

  return (
    <>
    <header
      className={`topbar${showCaptions ? " with-captions" : ""}`}
      data-tauri-drag-region
      style={
        {
          "--topbar-h": `${barHeight}px`,
          "--bar-scale": scale.toFixed(3),
        } as React.CSSProperties
      }
    >
      <div className="brand" data-tauri-drag-region>
        Hearsay
      </div>

      <div className="bar-group">
        {recording ? (
          <>
            <button type="button" className="record-button stop" onClick={stop} disabled={busy}>
              Stop recording
            </button>
            <div className="live-indicator">
              <span className="recording-dot" aria-hidden />
              <span className="live-elapsed">{formatClock(live?.elapsed_ms ?? 0)}</span>
              <span className="spacer" />
              {/* Two meters only while a microphone is actually open. Read from the
                  polled mode rather than from mute state, which is refreshed on start
                  and by the hotkey — not by a switch. */}
              {live?.mode === "conversation" ? (
                <>
                  <LevelMeter peak={live.mic_peak} label="You" />
                  <LevelMeter peak={live.system_peak} label="Them" />
                </>
              ) : (
                <LevelMeter peak={live?.system_peak ?? live?.peak ?? 0} />
              )}
            </div>
            {mute.applicable ? (
              <button
                type="button"
                className={`button mute-button${mute.muted ? " engaged" : ""}`}
                onClick={toggleMute}
              >
                {mute.muted ? "Unmute microphone" : "Mute microphone"}
                <span className="shortcut-hint">⌘⇧M</span>
              </button>
            ) : null}
            {mute.applicable ? (
              <button type="button" className="button mute-button" onClick={scrub}>
                Erase last 60 seconds
                <span className="shortcut-hint">⌘⇧X</span>
              </button>
            ) : null}
          </>
        ) : (
          <button
            type="button"
            className="record-button"
            onClick={start}
            disabled={busy || blocked}
            title={blocked ? "Finish setup before recording" : undefined}
          >
            Start recording
          </button>
        )}
      </div>

      <div className="bar-group stack">
        <ModeToggle mode={mode} onChange={changeMode} disabled={busy} />
        {showCaptions ? (
          <p className="bar-caption">
            {mode === "listen_only"
              ? recording
                ? "Your mic is off — switch to add it"
                : "Your mic stays off"
              : "Records you and them"}
          </p>
        ) : null}
      </div>

      <div className="bar-group stack">
        <select
          className="app-select"
          value={selectedApp}
          disabled={recording}
          onChange={(changed) => setSelectedApp(changed.target.value)}
        >
          <option value="">Everything the machine plays</option>
          {apps.map((app) => (
            <option key={app.key} value={app.key}>
              {app.is_playing ? `${app.name} — playing now` : app.name}
            </option>
          ))}
        </select>
        {showCaptions ? (
          <p className="bar-caption">
            {selectedApp ? "Just this app" : "Includes music"}
          </p>
        ) : null}
      </div>

      <span className="spacer" />

      <nav className="topbar-nav" aria-label="Views">
        <button
          type="button"
          className={`icon-nav${view === "recordings" ? " active" : ""}`}
          onClick={() => onViewChange("recordings")}
          title="Recordings"
          aria-label="Recordings"
        >
          <RecordingsIcon />
        </button>
        <button
          type="button"
          className={`icon-nav${view === "settings" ? " active" : ""}`}
          onClick={() => onViewChange("settings")}
          title="Settings"
          aria-label="Settings"
        >
          <SettingsIcon />
        </button>
      </nav>

      {/* Drag the bottom edge to resize. Sits above the bar's own drag region, or the
          window would move instead of the bar resizing. */}
      <div
        className="bar-resize"
        onPointerDown={startResize}
        onDoubleClick={() => setBarHeight(BAR_DEFAULT)}
        role="separator"
        aria-label="Resize the bar"
        aria-orientation="horizontal"
        aria-valuenow={barHeight}
        aria-valuemin={BAR_MIN}
        aria-valuemax={BAR_MAX}
        title="Drag to resize · double-click to reset"
      />
    </header>

    {/*
      * Everything the app has to *say*, in a strip of its own beneath the controls.
      *
      * These used to sit in the bar's first group alongside the record button. The group
      * is `flex: none` and the text does not wrap, so a long meeting title or a status
      * note simply widened it — and since the bar is `overflow: hidden`, whatever was to
      * the right got clipped. The source picker lost its label and the nav icons
      * disappeared altogether, which took Settings with them: the app was telling the
      * user something and hiding its own controls to do it.
      *
      * Below the bar there is a whole row to use, so a long title wraps instead of
      * pushing anything anywhere, and the controls above never move.
      */}
    {notices.length > 0 ? (
      <div className="bar-notices">{notices}</div>
    ) : null}
    </>
  );
}

/* Icons are inline SVG: no icon font to load, nothing fetched, and they inherit the
   current colour so the active state needs no second asset. */

function RecordingsIcon() {
  return (
    <svg viewBox="0 0 16 16" width="15" height="15" fill="none" aria-hidden>
      <rect x="2" y="3" width="12" height="10" rx="2" stroke="currentColor" strokeWidth="1.3" />
      <path d="M5 6.5h6M5 9.5h4" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" />
    </svg>
  );
}

function SettingsIcon() {
  // A real cog: a ring with lobed teeth. The earlier version was a circle with straight
  // radiating lines, which reads as a sun rather than a gear.
  return (
    <svg viewBox="0 0 24 24" width="16" height="16" fill="none" aria-hidden>
      <circle cx="12" cy="12" r="3" stroke="currentColor" strokeWidth="1.8" />
      <path
        d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"
        stroke="currentColor"
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/**
 * A level meter, drawn in plain white — a meter is not a recording signal.
 *
 * Labelled only when there are two of them: one meter needs no explaining, and the
 * labels match the transcript's sides, so the left one is the user either way.
 */
function LevelMeter({ peak, label }: { peak: number; label?: string }) {
  const bars = 5;
  const lit = Math.min(bars, Math.round(Math.sqrt(Math.max(0, peak)) * bars));
  const meter = (
    <span
      className="meter"
      aria-label={`${label ? `${label} level` : "Level"} ${Math.round(peak * 100)} percent`}
    >
      {Array.from({ length: bars }, (_, index) => (
        <span key={index} className={`meter-bar${index < lit ? " lit" : ""}`} />
      ))}
    </span>
  );

  if (!label) return meter;
  return (
    <span className="meter-pair">
      <span className="meter-label" aria-hidden>
        {label}
      </span>
      {meter}
    </span>
  );
}

interface ToggleProps {
  mode: Mode;
  onChange: (mode: Mode) => void;
  disabled: boolean;
}

/**
 * Choosing between the two modes, before a recording and during one.
 *
 * Live rather than locked, because the meeting that turns into a conversation is a real
 * thing that happens and the alternative is stopping and starting a second recording of
 * the same meeting. It stays a deliberate press: nothing switches on its own, and the
 * microphone only ever opens because someone pressed Conversation.
 *
 * Going up costs a sub-second gap in system audio, which is marked in the transcript.
 * Going down closes the microphone outright rather than muting it.
 */
export function ModeToggle({ mode, onChange, disabled }: ToggleProps) {
  return (
    <div className="mode-toggle" role="radiogroup" aria-label="Recording mode">
      <button
        type="button"
        role="radio"
        aria-checked={mode === "listen_only"}
        disabled={disabled}
        className={`mode-option${mode === "listen_only" ? " selected" : ""}`}
        onClick={() => onChange("listen_only")}
      >
        Listen only
      </button>
      <button
        type="button"
        role="radio"
        aria-checked={mode === "conversation"}
        disabled={disabled}
        className={`mode-option${mode === "conversation" ? " selected" : ""}`}
        onClick={() => onChange("conversation")}
      >
        Conversation
      </button>
    </div>
  );
}
