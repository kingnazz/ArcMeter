import { disable, enable, isEnabled } from "@tauri-apps/plugin-autostart";
import { isTauri } from "@tauri-apps/api/core";
import { Activity as ActivityIcon, Check, CloudOff, Copy, Gauge, Globe2, HardDrive, Laptop, RefreshCw, Save, Moon, Sun, Monitor, ShieldCheck, TriangleAlert } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type { ActivityTrackingStatus, AuthStatus, DashboardSnapshot, Device, ProviderQuotaState, Subscription } from "../types";
import { formatMinutes, formatRelativeTime, formatTokens, formatUsdCents, formatUsdTicks, providerLabel } from "../lib/format";
import { getActivityTrackingStatus, getAuthStatus, getSetting, requestAuthAccess, SessionExpiredError, setSetting, signIn, signOut } from "../lib/api";
import { ProviderMark } from "./ProviderMark";
import { UpdateSettingRow } from "./AppUpdater";
import { SegmentedControl } from "./Primitives";
import { LocalModelSettings } from "./LocalModels";

const preferenceSections = [{key:"general",label:"General"},{key:"appearance",label:"Appearance"},{key:"collection",label:"Collection"},{key:"providers",label:"Providers"},{key:"local-models",label:"Local Models"},{key:"sync",label:"Sync & account"},{key:"privacy",label:"Privacy"},{key:"updates",label:"Updates"}];

interface SettingsProps {
  initialSection?: string;
  data: DashboardSnapshot;
  claudeQuota?: ProviderQuotaState | null;
  grokQuota?: ProviderQuotaState | null;
  scanning: boolean;
  onScan: () => Promise<void>;
  onSync: () => Promise<void>;
  onSaveSubscription: (subscription: Subscription) => Promise<void>;
  onRenameDevice: (name: string) => Promise<Device>;
  onToggleClaudeQuota?: (enabled: boolean) => Promise<void>;
  onRefreshClaudeQuota?: () => Promise<void>;
  onToggleGrokQuota?: (enabled: boolean) => Promise<void>;
  onRefreshGrokQuota?: () => Promise<void>;
}

export function Settings({ initialSection = "general", data, claudeQuota, grokQuota, scanning, onScan, onSync, onSaveSubscription, onRenameDevice, onToggleClaudeQuota, onRefreshClaudeQuota, onToggleGrokQuota, onRefreshGrokQuota }: SettingsProps) {
  const [section, setSection] = useState(initialSection);
  const [deviceName, setDeviceName] = useState(data.device.friendlyName);
  const [savingDevice, setSavingDevice] = useState(false);
  const [autostart, setAutostart] = useState(false);
  const [closeToTray, setCloseToTray] = useState(true);
  const [message, setMessage] = useState<{ kind: "success" | "error"; text: string } | null>(null);
  const [auth, setAuth] = useState<AuthStatus>({ configured: false, signedIn: false, approvalRequired: false, email: null, expiresAt: null });
  const [syncing, setSyncing] = useState(false);
  const [activityStatus, setActivityStatus] = useState<ActivityTrackingStatus | null>(null);
  const [quotaBusy, setQuotaBusy] = useState(false);
  const [theme, setTheme] = useState(document.documentElement.dataset.theme ?? "system");
  const authRequest = useRef({ version: 0 });

  const refreshAuth = useCallback(async () => {
    const request = ++authRequest.current.version;
    const status = await getAuthStatus();
    if (request === authRequest.current.version) setAuth(status);
  }, []);

  function changeAuth(status: AuthStatus) {
    ++authRequest.current.version;
    setAuth(status);
    setMessage(null);
  }

  useEffect(() => {
    if (!isTauri()) return;
    void isEnabled().then(setAutostart).catch(() => setAutostart(false));
    void getSetting("close_to_tray").then((value) => setCloseToTray(value !== "false"));
  }, []);

  useEffect(() => {
    if (!isTauri()) return;
    const requests = authRequest.current;
    void refreshAuth().catch(() => setMessage({ kind: "error", text: "Could not check your ArcMeter account. Try again." }));
    return () => { ++requests.version; };
  }, [data.generatedAt, refreshAuth]);

  useEffect(() => {
    if (!isTauri()) return;
    void getActivityTrackingStatus().then(setActivityStatus);
  }, [data.generatedAt]);

  async function saveDeviceName() {
    if (deviceName.trim() === data.device.friendlyName || !deviceName.trim()) return;
    setSavingDevice(true);
    try {
      await onRenameDevice(deviceName.trim());
      setMessage({ kind: "success", text: "Device name saved" });
    } catch (reason) { setMessage({ kind: "error", text: reason instanceof Error ? reason.message : "Device name could not be saved" });
    } finally {
      setSavingDevice(false);
    }
  }

  async function toggleAutostart(next: boolean) {
    try {
      if (next) await enable(); else await disable();
      setAutostart(next);
    } catch {
      setMessage({ kind: "error", text: "Launch-at-login could not be changed on this system" });
    }
  }

  async function toggleCloseToTray(next: boolean) {
    try {
      await setSetting("close_to_tray", String(next));
      setCloseToTray(next);
    } catch { setMessage({ kind: "error", text: "Tray preference could not be saved" }); }
  }

  async function syncCloud() {
    setSyncing(true);
    try {
      await onSync();
      setMessage({ kind: "success", text: "Cloud metadata synchronized" });
    } catch (reason) {
      if (reason instanceof SessionExpiredError) {
        // Drop the rejected identity immediately, including when the status IPC
        // call fails. Invalidate any older in-flight status read as well.
        ++authRequest.current.version;
        setAuth((current) => ({ ...current, signedIn: false, approvalRequired: false, email: null, expiresAt: null }));
      }
      setMessage({ kind: "error", text: reason instanceof Error ? reason.message : String(reason) });
      await refreshAuth().catch(() => { /* Keep the known signed-out state if IPC is unavailable. */ });
    } finally {
      setSyncing(false);
    }
  }

  async function toggleActivity(key: "activity_claude_desktop_enabled" | "activity_browser_bridge_enabled", next: boolean) {
    try {
      await setSetting(key, String(next));
      setActivityStatus(await getActivityTrackingStatus());
      setMessage({ kind: "success", text: next ? "Activity tracking enabled" : "Activity tracking disabled" });
    } catch { setMessage({ kind: "error", text: "Activity tracking could not be changed" }); }
  }

  async function copyPairingToken() {
    if (!activityStatus?.pairingToken) return;
    await navigator.clipboard.writeText(activityStatus.pairingToken);
    setMessage({ kind: "success", text: "Browser pairing token copied" });
  }

  async function toggleClaudeQuota(enabled: boolean) {
    if (!onToggleClaudeQuota) return;
    setQuotaBusy(true);
    try {
      await onToggleClaudeQuota(enabled);
      setMessage({ kind: "success", text: enabled ? "Claude live limits enabled" : "Claude live limits disabled" });
    } catch {
      setMessage({ kind: "error", text: "Claude live limits could not be changed" });
    } finally {
      setQuotaBusy(false);
    }
  }

  async function refreshQuota() {
    if (!onRefreshClaudeQuota) return;
    setQuotaBusy(true);
    try {
      await onRefreshClaudeQuota();
      setMessage({ kind: "success", text: "Claude live limits refreshed" });
    } catch {
      setMessage({ kind: "error", text: "Claude live limits could not be refreshed" });
    } finally {
      setQuotaBusy(false);
    }
  }

  async function toggleGrokQuota(enabled: boolean) {
    if (!onToggleGrokQuota) return;
    setQuotaBusy(true);
    try {
      await onToggleGrokQuota(enabled);
      setMessage({ kind: "success", text: enabled ? "Grok live limits enabled" : "Grok live limits disabled" });
    } catch {
      setMessage({ kind: "error", text: "Grok live limits could not be changed" });
    } finally {
      setQuotaBusy(false);
    }
  }

  async function refreshGrokQuota() {
    if (!onRefreshGrokQuota) return;
    setQuotaBusy(true);
    try {
      await onRefreshGrokQuota();
      setMessage({ kind: "success", text: "Grok live limits refreshed" });
    } catch {
      setMessage({ kind: "error", text: "Grok live limits could not be refreshed" });
    } finally {
      setQuotaBusy(false);
    }
  }

  const claudeDesktopStatusLabel = activityStatus
    ? activityStatus.claudeDesktopSupported
      ? activityStatus.claudeDesktopEnabled ? "Tracking" : "Off"
      : "macOS only"
    : data.device.os === "macos" ? "Checking" : "macOS only";

  return (
    <div className="preferences"><nav className="preferences-nav" aria-label="Preference sections">{preferenceSections.map((item) => <button type="button" key={item.key} aria-current={section === item.key ? "page" : undefined} className={section === item.key ? "active" : ""} onClick={() => setSection(item.key)}>{item.label}</button>)}</nav><div className="settings-layout">
      {message ? <div className={`toast toast-${message.kind}`} role={message.kind === "error" ? "alert" : "status"}>{message.kind === "error" ? <TriangleAlert aria-hidden="true" /> : <Check aria-hidden="true" />}<span>{message.text}</span><button type="button" aria-label="Dismiss notification" onClick={() => setMessage(null)}>×</button></div> : null}
      <div hidden={section !== "local-models"}><LocalModelSettings data={data.localModels} onRefresh={onScan} /></div>
      <section className="settings-section" hidden={section !== "sync"}>
        <SettingsHeading title="Account" description="Secure cloud sync across your ArcMeter devices." />
        <AccountPanel auth={auth} onChange={changeAuth} />
      </section>

      <section className="settings-section" hidden={section !== "providers"}>
        <SettingsHeading title="Grok live limits" description="Experimental · server-reported Grok subscription quota, separate from Grok Build telemetry and Grok Web activity." />
        <div className="settings-panel claude-quota-setting">
          <span className="setting-row-icon"><Gauge /></span>
          <div>
            <strong>Grok live limits <small>Experimental</small></strong>
            <p>Uses your existing Grok CLI sign-in. ArcMeter reads it in Rust only and sends it directly to xAI; credentials are never stored or sent to the interface.</p>
            <span className={`quota-setting-status quota-setting-${grokQuota?.status ?? "not_configured"}`}>
              {grokQuota?.enabled ? grokQuota.message : "Not connected"}
              {grokQuota?.planLabel ? ` ${grokQuota.planLabel}.` : ""}
              {grokQuota?.observedAt ? ` Last refreshed ${formatRelativeTime(grokQuota.observedAt)}.` : ""}
            </span>
          </div>
          <div className="quota-setting-actions">
            {grokQuota?.enabled ? <button type="button" className="secondary-button" disabled={quotaBusy} onClick={() => void refreshGrokQuota()}><RefreshCw className={quotaBusy ? "spin" : ""} />Refresh now</button> : null}
            <label className="switch-label compact"><span className="sr-only">Grok live limits</span><input type="checkbox" checked={grokQuota?.enabled ?? false} disabled={quotaBusy || !onToggleGrokQuota} onChange={(event) => void toggleGrokQuota(event.target.checked)} /><i /></label>
          </div>
        </div>
      </section>

      <section className="settings-section" hidden={section !== "providers"}>
        <SettingsHeading title="Claude live limits" description="Experimental · server-reported Claude account quota, separate from local usage." />
        <div className="settings-panel claude-quota-setting">
          <span className="setting-row-icon"><Gauge /></span>
          <div>
            <strong>Claude live limits <small>Experimental</small></strong>
            <p>Reads your existing Claude Code sign-in locally to show server-reported usage limits. Credentials never leave this device except when sent directly to Anthropic.</p>
            <span className={`quota-setting-status quota-setting-${claudeQuota?.status ?? "not_configured"}`}>
              {claudeQuota?.enabled ? claudeQuota.message : "Not connected"}
              {claudeQuota?.observedAt ? ` Last refreshed ${formatRelativeTime(claudeQuota.observedAt)}.` : ""}
            </span>
          </div>
          <div className="quota-setting-actions">
            {claudeQuota?.enabled ? <button type="button" className="secondary-button" disabled={quotaBusy} onClick={() => void refreshQuota()}><RefreshCw className={quotaBusy ? "spin" : ""} />Refresh now</button> : null}
            <label className="switch-label compact"><span className="sr-only">Claude live limits</span><input type="checkbox" checked={claudeQuota?.enabled ?? false} disabled={quotaBusy || !onToggleClaudeQuota} onChange={(event) => void toggleClaudeQuota(event.target.checked)} /><i /></label>
          </div>
        </div>
      </section>

      <section className="settings-section" hidden={section !== "general"}>
        <SettingsHeading title="Devices" description="Each installation has a stable identity independent of its hostname." />
        <div className="settings-panel device-panel">
          <div className="device-avatar"><Laptop /></div>
          <div className="device-main">
            <label>Friendly name<input value={deviceName} maxLength={80} onChange={(event) => setDeviceName(event.target.value)} /></label>
            <div className="device-meta">
              <span>{osLabel(data.device.os)} · {data.device.architecture}</span>
              <span>ArcMeter {data.device.appVersion}</span>
              <span>Seen {formatRelativeTime(data.device.lastSeenAt)}</span>
            </div>
          </div>
          <button type="button" className="icon-button labeled" disabled={savingDevice || !deviceName.trim() || deviceName.trim() === data.device.friendlyName} onClick={() => void saveDeviceName()}><Save />Save</button>
          <ConnectionStatus device={data.device} />
        </div>
      </section>

      <section className="settings-section" hidden={section !== "collection"}>
        <SettingsHeading title="AI sources" description="Tool telemetry does not establish inference location. Routing remains unknown; sensitive content stays outside ArcMeter." action={<button type="button" className="secondary-button" onClick={() => void onScan()} disabled={scanning}><RefreshCw className={scanning ? "spin" : ""} />{scanning ? "Scanning" : "Scan now"}</button>} />
        <div className="source-settings-grid">
          {data.sources.map((source) => (
            <article className="source-setting" key={source.provider}>
              <ProviderMark provider={source.provider} />
              <div className="source-setting-title"><strong>{source.label}</strong><span>{source.provider === "claude" ? `${source.detected ? "Detected" : "Not detected"} · CLI telemetry only` : source.detected ? "Detected" : "Not detected"}</span></div>
              <StatusBadge status={source.detected ? source.status : "idle"} />
              <dl>
                {source.provider === "grok" || source.provider === "claude" ? <div><dt>Sessions</dt><dd>{source.measuredSessions.toLocaleString()}</dd></div> : null}
                <div><dt>{source.provider === "grok" ? "Measured turns" : source.provider === "claude" ? "Requests" : "Measured events"}</dt><dd>{(source.provider === "grok" ? source.measuredTurns : source.measuredRecords).toLocaleString()}</dd></div>
                <div><dt>Measured tokens</dt><dd>{formatTokens(source.measuredTokens)}</dd></div>
                {source.provider === "claude" ? <div><dt>Cache reads</dt><dd>{formatTokens(source.cacheReadTokens)}</dd></div> : null}
                {source.provider === "claude" ? <div><dt>Cache writes</dt><dd>{formatTokens(source.cacheWriteTokens)}</dd></div> : null}
                {source.provider === "grok" && source.nativeCostUsdTicks !== null ? <div><dt>Recorded native cost</dt><dd>{formatUsdTicks(source.nativeCostUsdTicks)}</dd></div> : null}
                <div><dt>{source.provider === "grok" ? "Last activity" : "Last usage"}</dt><dd>{formatRelativeTime(source.lastUsageAt)}</dd></div>
                <div><dt>Last scan</dt><dd>{formatRelativeTime(source.lastScanAt)}</dd></div>
              </dl>
              {source.diagnostics[0] ? <p className="source-diagnostic"><TriangleAlert />{source.diagnostics[0].message}</p> : null}
            </article>
          ))}
          <article className="source-setting">
            <ProviderMark provider="claude" />
            <div className="source-setting-title"><strong>Claude Desktop</strong><span>Foreground activity only · no token telemetry</span></div>
            <StatusBadge status={activityStatus?.claudeDesktopEnabled ? "healthy" : "idle"} label={claudeDesktopStatusLabel} />
            <dl>
              <div><dt>Recorded activity</dt><dd>{formatMinutes(activityStatus?.claudeDesktopMinutes ?? 0)}</dd></div>
              <div><dt>Measured tokens</dt><dd>Unavailable</dd></div>
              <div><dt>Last activity</dt><dd>{formatRelativeTime(activityStatus?.claudeDesktopLastActivityAt ?? null)}</dd></div>
              <div><dt>History</dt><dd>Since enabled</dd></div>
            </dl>
          </article>
        </div>
      </section>

      <section className="settings-section" hidden={section !== "collection"}>
        <SettingsHeading title="Activity tracking" description="Optional foreground-time signals for apps that do not expose trustworthy token telemetry." />
        <div className="settings-panel toggles-panel">
          <SettingToggle
            icon={<ActivityIcon />}
            title="Claude Desktop active minutes"
            detail={activityStatus?.claudeDesktopSupported ? "Counts a minute only while Claude Desktop is the frontmost macOS app. No window titles or conversation content are read." : "Available in the macOS build. Enable it there to count foreground Claude Desktop minutes."}
            checked={activityStatus?.claudeDesktopEnabled ?? false}
            disabled={!activityStatus?.claudeDesktopSupported}
            onChange={(value) => void toggleActivity("activity_claude_desktop_enabled", value)}
          />
          <SettingToggle
            icon={<Globe2 />}
            title="Grok web active minutes"
            detail="Accepts one-minute grok.com active-tab signals from the ArcMeter browser extension over this computer's loopback address."
            checked={activityStatus?.browserBridgeEnabled ?? false}
            onChange={(value) => void toggleActivity("activity_browser_bridge_enabled", value)}
          />
          {activityStatus?.browserBridgeEnabled ? (
            <div className="setting-row bridge-pairing-row">
              <span className="setting-row-icon"><ShieldCheck /></span>
              <div>
                <strong>Browser extension pairing</strong>
                <p>Load <code>extensions/arcmeter-browser-activity</code> as an unpacked Chrome-compatible extension, then paste this local-only token into its Options page. Bridge port: {activityStatus.browserBridgePort}.</p>
                <div className="pairing-token"><input aria-label="Browser pairing token" readOnly value={activityStatus.pairingToken} /><button type="button" className="icon-button" aria-label="Copy browser pairing token" onClick={() => void copyPairingToken()}><Copy /></button></div>
              </div>
            </div>
          ) : null}
          <div className="activity-privacy-note"><ShieldCheck /> Activity-only events contain a source, device, and UTC minute. They never claim token usage or API cost.</div>
        </div>
      </section>

      <section className="settings-section" hidden={section !== "providers"}>
        <SettingsHeading title="Subscriptions" description="Track actual recurring cost separately from API-equivalent value." action={<span className="subscription-total">{formatUsdCents(data.metrics.monthlySubscriptionUsdCents)} / month</span>} />
        <div className="subscriptions-list">
          {data.subscriptions.length ? data.subscriptions.map((subscription) => <SubscriptionRow key={subscription.id} subscription={subscription} onSave={onSaveSubscription} />) : <p className="preferences-empty">No subscriptions configured.</p>}
        </div>
      </section>

      <section className="settings-section" hidden={section !== "general"}>
        <SettingsHeading title="Application" description="Background utility behavior on this computer." />
        <div className="settings-panel toggles-panel">
          <SettingToggle icon={<RefreshCw />} title="Launch at login" detail="Start ArcMeter quietly after you sign in to this computer." checked={autostart} onChange={(value) => void toggleAutostart(value)} />
          <SettingToggle icon={<HardDrive />} title="Keep running in tray" detail="Closing the dashboard keeps local collection active." checked={closeToTray} onChange={(value) => void toggleCloseToTray(value)} />

        </div>
      </section>

      <section className="settings-section" hidden={section !== "appearance"}>
        <SettingsHeading title="Appearance" description="A calm workspace, in any light." />
        <div className="settings-panel appearance-panel">
          <div className="theme-preview" aria-hidden="true"><div /><div><i /><i /><i /><span /></div></div>
          <div><strong>Interface theme</strong><p>System follows this computer’s appearance.</p>
          <SegmentedControl label="Appearance" value={theme} options={[{value:"dark",label:"Dark",icon:<Moon />},{value:"light",label:"Light",icon:<Sun />},{value:"system",label:"System",icon:<Monitor />}]} onChange={(next) => {
            const previous = theme; setTheme(next); document.documentElement.dataset.theme = next;
            void setSetting("theme",next).catch(() => { setTheme(previous); document.documentElement.dataset.theme = previous; setMessage({ kind: "error", text: "Appearance could not be saved" }); });
          }} /></div>
        </div>
      </section>
      <section className="settings-section" hidden={section !== "sync"}><SettingsHeading title="Synchronization" description="Combine normalized metadata across your devices." /><div className="settings-panel">          <div className="setting-row">
            <span className="setting-row-icon"><CloudOff /></span>
            <div><strong>Cross-device sync</strong><p>{auth.signedIn ? `Connected as ${auth.email ?? "ArcMeter user"}. Sync sends normalized metadata only.` : auth.approvalRequired ? "Paused until you allow access to your saved sign-in above." : "Sign in to combine this computer with your other ArcMeter devices."}</p></div>
            <button type="button" className="secondary-button" disabled={!auth.signedIn || syncing} onClick={() => void syncCloud()}><RefreshCw className={syncing ? "spin" : ""} />{syncing ? "Syncing" : "Sync now"}</button>
          </div>
</div></section>
      <section className="settings-section" hidden={section !== "privacy"}>
        <SettingsHeading title="Privacy" description="Understand what enters your ledger." />
        <div className="settings-panel privacy-panel">
          <ShieldCheck /><div><h3>Usage metadata. Nothing from your conversations.</h3><p>ArcMeter never collects prompts, responses, source code, full file paths, or conversation titles.</p></div>
          <dl><div><dt>Stored locally</dt><dd>Token counts, safe model identifiers, sanitized project names, timestamps, and device metadata.</dd></div><div><dt>Runtime inventory</dt><dd>Endpoints, loaded state, and observations stay on this computer.</dd></div><div><dt>Optional cloud sync</dt><dd>Normalized metadata only. Sign-in credentials use the operating system credential store.</dd></div><div><dt>Telemetry layers</dt><dd>Runtime and tool counts remain separate. Routing stays unknown unless a source establishes it.</dd></div></dl>
        </div>
      </section>
      <section className="settings-section" hidden={section !== "updates"}><SettingsHeading title="Updates" description="Keep your desktop app current." /><div className="settings-panel"><UpdateSettingRow currentVersion={data.device.appVersion} /></div></section>
    </div></div>
  );
}

function AccountPanel({ auth, onChange }: { auth: AuthStatus; onChange: (status: AuthStatus) => void }) {
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  async function submit(event: React.FormEvent) {
    event.preventDefault();
    setBusy(true); setError(null);
    try {
      onChange(await signIn(email, password));
      setPassword("");
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally { setBusy(false); }
  }
  async function allowAccess() {
    setBusy(true); setError(null);
    try {
      onChange(await requestAuthAccess());
    } catch {
      setError("Access was not allowed. Try again, or sign in below to replace the saved sign-in.");
    } finally { setBusy(false); }
  }
  if (!auth.configured) {
    return (
      <div className="settings-panel account-panel">
        <div className="settings-icon"><CloudOff /></div>
        <div><strong>Cloud account not configured</strong><p>Cloud sync is unavailable in this build. Your local dashboard is fully available offline.</p></div>
        <button type="button" className="secondary-button" disabled>Sign in</button>
      </div>
    );
  }
  if (auth.signedIn) {
    return (
      <div className="settings-panel account-panel">
        <div className="settings-icon"><ShieldCheck /></div>
        <div><strong>{auth.email}</strong><p>Refresh credentials are protected by Windows Credential Manager or macOS Keychain—not SQLite, files, or renderer storage.</p></div>
        <button type="button" className="secondary-button" onClick={() => void signOut().then(onChange)}>Sign out</button>
      </div>
    );
  }
  return (
    <>
    {auth.approvalRequired ? (
      <div className="settings-panel account-panel">
        <div className="settings-icon"><ShieldCheck /></div>
        <div><strong>Allow access to your saved sign-in</strong><p>macOS protects the sign-in saved by another build of ArcMeter. Allow it once to resume cloud sync, or sign in again below.</p></div>
        <button type="button" className="secondary-button" disabled={busy} onClick={() => void allowAccess()}>Allow access</button>
      </div>
    ) : null}
    <form className="settings-panel account-panel auth-form" onSubmit={(event) => void submit(event)}>
      <div className="settings-icon"><ShieldCheck /></div>
      <div className="auth-fields">
        <input type="email" autoComplete="email" aria-label="Email" placeholder="Email" value={email} onChange={(event) => setEmail(event.target.value)} required />
        <input type="password" autoComplete="current-password" aria-label="Password" placeholder="Password" value={password} onChange={(event) => setPassword(event.target.value)} required />
        {error ? <small>{error}</small> : null}
      </div>
      <button type="submit" className="secondary-button" disabled={busy}>{busy ? "Signing in" : "Sign in"}</button>
    </form>
    </>
  );
}

function SettingsHeading({ title, description, action }: { title: string; description: string; action?: React.ReactNode }) {
  return <div className="settings-heading"><div><h2>{title}</h2><p>{description}</p></div>{action}</div>;
}

function SubscriptionRow({ subscription, onSave }: { subscription: Subscription; onSave: (subscription: Subscription) => Promise<void> }) {
  const [draft, setDraft] = useState(subscription);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const changed = JSON.stringify(draft) !== JSON.stringify(subscription);
  async function save() {
    setSaving(true);
    setError(null);
    try { await onSave(draft); } catch (reason) { setError(reason instanceof Error ? reason.message : "Subscription could not be saved"); } finally { setSaving(false); }
  }
  return (
    <div className="subscription-row">
      <div className={`subscription-mark subscription-${subscription.provider}`}><span /></div>
      <div className="subscription-name"><strong>{providerLabel(subscription.provider)}</strong><input aria-label={`${providerLabel(subscription.provider)} plan name`} value={draft.planName} onChange={(event) => setDraft({ ...draft, planName: event.target.value })} /></div>
      <label className="price-input"><span>$</span><input aria-label={`${providerLabel(subscription.provider)} monthly price`} type="number" min="0" step="0.01" value={(draft.monthlyPriceUsdCents / 100).toFixed(2)} onChange={(event) => setDraft({ ...draft, monthlyPriceUsdCents: Math.max(0, Math.round(Number(event.target.value) * 100)) })} /><small>/ month</small></label>
      <label className="switch-label"><span>{draft.active ? "Active" : "Inactive"}</span><input type="checkbox" checked={draft.active} onChange={(event) => setDraft({ ...draft, active: event.target.checked })} /><i /></label>
      <button type="button" className="icon-button" aria-label="Save subscription" disabled={!changed || saving} onClick={() => void save()}><Save /></button>
      {error ? <small className="subscription-error" role="alert">{error}</small> : null}
    </div>
  );
}

function SettingToggle({ icon, title, detail, checked, disabled = false, onChange }: { icon: React.ReactNode; title: string; detail: string; checked: boolean; disabled?: boolean; onChange: (value: boolean) => void }) {
  return (
    <div className="setting-row">
      <span className="setting-row-icon">{icon}</span>
      <div><strong>{title}</strong><p>{detail}</p></div>
      <label className="switch-label compact"><span className="sr-only">{title}</span><input type="checkbox" checked={checked} disabled={disabled} onChange={(event) => onChange(event.target.checked)} /><i /></label>
    </div>
  );
}

function StatusBadge({ status, label }: { status: string; label?: string }) {
  const displayLabel = label ?? (status === "idle" ? "Idle" : `${status[0]?.toUpperCase() ?? ""}${status.slice(1)}`);
  return <span className={`status-badge status-badge-${status}`}><i />{displayLabel}</span>;
}

function ConnectionStatus({ device }: { device: Device }) {
  return <div className={`connection-state connection-${device.syncStatus}`}><span /><div><strong>{device.syncStatus === "local_only" ? "Local only" : device.syncStatus}</strong><small>{device.lastSyncAt ? `Synced ${formatRelativeTime(device.lastSyncAt)}` : "Not yet synced"}</small></div></div>;
}

function osLabel(os: string): string {
  if (os === "windows") return "Windows";
  if (os === "macos") return "macOS";
  return os;
}
