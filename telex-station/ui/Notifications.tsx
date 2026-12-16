import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { text, tier } from "./model";

type Key = { tier: string } | { kind: string };
const sounds = {
  default: "Windows default",
  im: "Instant message",
  mail: "New mail",
  reminder: "Reminder",
  sms: "Text message",
  silent: "No sound",
  wave: "Custom WAV",
};
type Sound = keyof typeof sounds;
type Rule = {
  key: Key;
  popup: boolean;
  sound: Sound;
  wave_name: string | null;
};
type Settings = {
  configured: boolean;
  enabled: boolean;
  rules: Rule[];
  windows_sound_warning: string | null;
};
const call = <T,>(action: string, args: Record<string, unknown> = {}) =>
  invoke<T>("station", { command: { action, ...args } });
const label = (key: Key) =>
  "tier" in key ? tier(key.tier).name : `Kind: ${text(key.kind)}`;

export function Notifications({ openLog }: { openLog: () => void }) {
  const [settings, setSettings] = useState<Settings | null>(null),
    [busy, setBusy] = useState(false);
  const [status, setStatus] = useState(""),
    [error, setError] = useState(""),
    [kind, setKind] = useState("");
  const saving = useRef(false);
  useEffect(() => {
    let active = true;
    call<Settings>("alert_settings")
      .then((s) => {
        if (active) setSettings(s);
      })
      .catch((e) => {
        if (active) setError(text(e));
      });
    return () => {
      active = false;
    };
  }, []);
  async function act(work: () => Promise<string>, pending?: Settings) {
    if (saving.current) return;
    saving.current = true;
    setBusy(true);
    setError("");
    setStatus("Applying notification settings…");
    if (pending) setSettings(pending);
    try {
      const message = await work();
      setSettings(await call<Settings>("alert_settings"));
      setStatus(message);
    } catch (e) {
      if (pending) setSettings(settings);
      setStatus("");
      setError(text(e));
    } finally {
      saving.current = false;
      setBusy(false);
    }
  }
  function save(key: Key, popup: boolean, sound: Sound) {
    void act(
      async () => {
        await call("save_alert", { key, popup, sound });
        return `Saved ${label(key)}.`;
      },
      settings
        ? {
            ...settings,
            rules: settings.rules.map((r) =>
              r.key === key ? { ...r, popup, sound } : r,
            ),
          }
        : undefined,
    );
  }
  function row(r: Rule) {
    const name = label(r.key);
    const kindOverride = "kind" in r.key ? r.key.kind : null;
    return (
      <tr key={JSON.stringify(r.key)}>
        <th scope="row">{name}</th>
        <td>
          <input
            aria-label={`${name} popup`}
            type="checkbox"
            checked={r.popup}
            onChange={(e) => save(r.key, e.target.checked, r.sound)}
          />
        </td>
        <td>
          <select
            aria-label={`${name} sound`}
            value={r.sound}
            onChange={(e) => save(r.key, r.popup, e.target.value as Sound)}
          >
            {Object.entries(sounds)
              .filter(([id]) => id !== "wave" || r.wave_name)
              .map(([id, title]) => (
                <option key={id} value={id}>
                  {id === "wave" ? `WAV: ${text(r.wave_name)}` : title}
                </option>
              ))}
          </select>
        </td>
        <td>
          <label className="btn file-choice">
            Choose WAV…
            <input
              aria-label={`Choose WAV for ${name}`}
              type="file"
              accept=".wav,audio/wav,audio/x-wav"
              onChange={(e) => {
                const file = e.target.files?.[0];
                e.target.value = "";
                if (!file) return;
                void act(async () => {
                  if (file.size > 2 * 1024 * 1024)
                    throw Error("Choose a WAV of 2 MiB or less.");
                  const bytes = Array.from(
                    new Uint8Array(await file.arrayBuffer()),
                  );
                  await call("import_wave", {
                    key: r.key,
                    name: file.name,
                    bytes,
                  });
                  return `Saved ${text(file.name)} for ${name}.`;
                });
              }}
            />
          </label>
        </td>
        <td>
          <button
            className="btn"
            aria-label={`Test ${name} alert`}
            disabled={
              !settings?.configured ||
              !settings.enabled ||
              (!r.popup && r.sound === "silent")
            }
            onClick={() =>
              void act(() => call<string>("test_alert", { key: r.key }))
            }
          >
            Test alert
          </button>
          {kindOverride !== null && (
            <button
              className="link"
              aria-label={`Remove ${name} override`}
              onClick={() =>
                void act(async () => {
                  await call("remove_alert", {
                    kind: kindOverride,
                  });
                  return "Override removed; attention settings apply.";
                })
              }
            >
              Remove
            </button>
          )}
        </td>
      </tr>
    );
  }
  return (
    <section
      className="notification-settings"
      aria-label="Notification preferences"
    >
      <p>
        New messages sent directly to your attended addresses can show a Windows
        popup and play a sound. These settings apply while Station is open or in
        the tray.
      </p>
      {error && (
        <p role="alert" className="strip strip-trouble">
          {error}
        </p>
      )}
      <p role="status" className="muted small">
        {status}
      </p>
      {settings?.windows_sound_warning && (
        <p className="strip strip-trouble">
          {text(settings.windows_sound_warning)}. Check{" "}
          <strong>Allow notifications to play sounds</strong> in Windows
          Settings → System → Notifications. Station does not change Windows
          settings.
        </p>
      )}
      {!settings ? (
        <button
          className="btn"
          disabled={busy}
          onClick={() => void act(async () => "Settings loaded.")}
        >
          Reload notification settings
        </button>
      ) : (
        <fieldset disabled={busy}>
          <legend>Incoming personal messages</legend>
          {!settings.configured && (
            <p className="strip strip-trouble">
              Notifications are disabled in station.toml. Set notifications =
              true and restart to enable delivery and tests.
            </p>
          )}
          <label>
            <input
              type="checkbox"
              checked={settings.enabled}
              onChange={(e) => {
                const enabled = e.target.checked;
                void act(
                  async () => {
                    await call("alert_master", { enabled });
                    return enabled
                      ? "Local alerts enabled."
                      : "All local alerts paused.";
                  },
                  { ...settings, enabled },
                );
              }}
            />{" "}
            Enable local alerts
          </label>
          <p>
            Choose by attention level, or add an exact Telex message kind such
            as <code>question</code> or <code>note</code>. A kind override takes
            precedence.
          </p>
          <div className="notification-table">
            <table>
              <thead>
                <tr>
                  <th>Messages</th>
                  <th>Popup</th>
                  <th>Sound</th>
                  <th>Custom sound</th>
                  <th>Preview</th>
                </tr>
              </thead>
              <tbody>{settings.rules.map(row)}</tbody>
            </table>
          </div>
          <form
            className="explorer-controls"
            onSubmit={(e) => {
              e.preventDefault();
              const k = kind.trim();
              if (!k) return;
              void act(async () => {
                if (
                  settings.rules.some(
                    (r) => "kind" in r.key && r.key.kind === k,
                  )
                )
                  throw Error("That kind already has an override.");
                await call("save_alert", {
                  key: { kind: k },
                  popup: true,
                  sound: "default",
                });
                setKind("");
                return `Added kind: ${text(k)}.`;
              });
            }}
          >
            <label>
              Exact message kind{" "}
              <input
                value={kind}
                maxLength={128}
                placeholder="e.g. question"
                onChange={(e) => setKind(e.target.value)}
              />
            </label>
            <button className="btn" disabled={!kind.trim()}>
              Add override
            </button>
          </form>
          <p>
            WAVs are copied locally: uncompressed 8- or 16-bit PCM, mono/stereo,
            up to 10 seconds and 2 MiB. Test alert uses the selected channels
            without sending a Telex message.
          </p>
        </fieldset>
      )}
      <p>
        Muted threads, CC, Explorer traffic and startup backfill stay quiet.
        Windows notification settings, Do Not Disturb, and system sound volume
        can suppress alerts.
      </p>
      <div className="explorer-controls">
        <button
          className="btn"
          disabled={busy}
          onClick={() =>
            void act(async () => {
              await call("open_windows_notification_settings");
              return "Opened Windows notification settings.";
            })
          }
        >
          Open Windows notification settings
        </button>
        <button
          className="btn"
          disabled={busy}
          onClick={() =>
            void act(async () => "Rechecked Windows sound settings.")
          }
        >
          Recheck sound settings
        </button>
        <button className="link" onClick={openLog}>
          View alert history
        </button>
      </div>
    </section>
  );
}
