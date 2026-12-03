import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { PhoneAccess } from "./PhoneAccess";
import { hostVersion, loader, onLoaderRetry, rpc, setWindowActions, ui, usePluginI18n } from "../host/runtime";

type Step = "node" | "packages" | "connect";
type Status = {
  status: "waiting" | "installing" | "starting" | "ready" | "error";
  detail: string;
  step?: Step;
  progress?: number;
  mode?: "install" | "update";
};
type McpServer = { name: string; url: string; token_configured: boolean };
const URL = "/api/ui/plugins/openmausbot/proxy/";

/**
 * The OpenMausBot web app, behind POM's own loader and installer (host version 7).
 * The screen draws no loading state of its own: it maps the supervisor's status
 * to `loader.*` and installs by itself the first time someone opens it.
 */
export function Main() {
  const { t: translate } = usePluginI18n();
  // `t` is a new function on every render; the status effect must not run on renders.
  const t = useRef(translate);
  t.current = translate;
  const [status, setStatus] = useState<Status | null>(null);
  const [phoneOpen, setPhoneOpen] = useState(false);
  const [mcpOpen, setMcpOpen] = useState(false);
  const [mcpServers, setMcpServers] = useState<McpServer[]>([]);
  const [mcpName, setMcpName] = useState("");
  const [mcpUrl, setMcpUrl] = useState("");
  const [mcpToken, setMcpToken] = useState("");
  const [mcpBusy, setMcpBusy] = useState(false);
  const [mcpError, setMcpError] = useState<string | null>(null);
  // An install ran in this mount: the end is a success, not a plain opening.
  const installed = useRef(false);
  // `install` or `update`: `starting` carries no mode, and the bar keeps its title.
  const mode = useRef<Status["mode"]>(undefined);
  // The install was asked for once already in this mount.
  const asked = useRef(false);
  // The app was on screen, so a later error means it stopped.
  const opened = useRef(false);

  const load = useCallback(() => {
    rpc<Status>("status").then(setStatus, (reason: unknown) =>
      setStatus({ status: "error", detail: reason instanceof Error ? reason.message : String(reason) }),
    );
  }, []);
  const install = useCallback(() => {
    asked.current = true;
    rpc<{ error?: string }>("install", {}).then(
      (reply) => (reply?.error ? setStatus({ status: "error", detail: reply.error }) : load()),
      (reason: unknown) => setStatus({ status: "error", detail: reason instanceof Error ? reason.message : String(reason) }),
    );
  }, [load]);
  const loadMcpServers = useCallback(async () => {
    setMcpError(null);
    try {
      setMcpServers(await rpc<McpServer[]>("mcp_servers"));
    } catch (reason) {
      setMcpError(reason instanceof Error ? reason.message : String(reason));
    }
  }, []);
  const addMcpServer = async (event: FormEvent) => {
    event.preventDefault();
    setMcpBusy(true);
    setMcpError(null);
    try {
      const servers = await rpc<McpServer[]>("mcp_server.add", { name: mcpName, url: mcpUrl, token: mcpToken });
      setMcpServers(servers);
      setMcpName("");
      setMcpUrl("");
      setMcpToken("");
      load();
    } catch (reason) {
      setMcpError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setMcpBusy(false);
    }
  };
  const removeMcpServer = async (name: string) => {
    setMcpBusy(true);
    setMcpError(null);
    try {
      setMcpServers(await rpc<McpServer[]>("mcp_server.remove", { name }));
      load();
    } catch (reason) {
      setMcpError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setMcpBusy(false);
    }
  };

  // Covered from the first render, before the first status answers.
  useEffect(() => void loader.show(), []);
  const installing = status?.status === "installing";
  useEffect(() => {
    load();
    const timer = window.setInterval(load, installing ? 1000 : 2500);
    return () => window.clearInterval(timer);
  }, [load, installing]);
  // `rpc.install` moves the status off the error before it answers.
  useEffect(() => onLoaderRetry(install), [install]);

  useEffect(() => {
    if (!status) return;
    const say = t.current;
    if (status.mode) mode.current = status.mode;
    const title = say(mode.current === "update" ? "loader.updating" : "loader.installing");
    switch (status.status) {
      case "waiting":
        if (!asked.current) install();
        void loader.show();
        break;
      case "installing":
        installed.current = true;
        void loader.progress({ title, progress: status.progress ?? 0, message: status.step ? say(`step.${status.step}`) : undefined });
        break;
      case "starting":
        void (installed.current
          ? loader.progress({ title, progress: 100, message: say("step.starting") })
          : loader.show({ message: say("step.starting") }));
        break;
      case "error":
        void loader.error({ title: opened.current ? say("loader.stopped") : undefined, message: status.detail });
        break;
      case "ready":
        // The iframe's load opens the screen.
        break;
    }
  }, [status, install]);

  // Host version 10: the two preferences live on the window's title bar, not over the app.
  const ready = status?.status === "ready";
  const [titleBar, setTitleBar] = useState(false);
  const mcpLabel = translate("mcp.open");
  const phoneLabel = translate("access.open");
  const openMcp = useCallback(() => {
    setPhoneOpen(false);
    setMcpOpen((open) => !open);
    void loadMcpServers();
  }, [loadMcpServers]);
  const openPhone = useCallback(() => {
    setMcpOpen(false);
    setPhoneOpen((open) => !open);
  }, []);
  useEffect(() => {
    if (!ready) return;
    const clear = setWindowActions(
      [
        { id: "mcp", label: mcpLabel, icon: "server", active: mcpOpen },
        { id: "phone", label: phoneLabel, icon: "phone", active: phoneOpen },
      ],
      (id) => (id === "mcp" ? openMcp() : id === "phone" ? openPhone() : undefined),
    );
    setTitleBar(clear !== null);
    return () => clear?.();
  }, [ready, mcpLabel, phoneLabel, mcpOpen, phoneOpen, openMcp, openPhone]);

  const frameLoaded = () => {
    opened.current = true;
    void (installed.current ? loader.success() : loader.hide());
    installed.current = false;
  };

  if (hostVersion() < 7) {
    const { ErrorState } = ui();
    return <ErrorState title={translate("main.title")} error={translate("main.hostTooOld")} />;
  }
  return (
    <div className="pb-page pb-stack">
      {ready && !titleBar ? (
        <>
          <button type="button" className="pb-mcp-open" onClick={() => { setMcpOpen(true); void loadMcpServers(); }}>{translate("mcp.open")}</button>
          <button type="button" className="pb-phone" onClick={() => setPhoneOpen(true)}>{translate("access.open")}</button>
        </>
      ) : null}
      {phoneOpen ? <PhoneAccess top={titleBar} onClose={() => setPhoneOpen(false)} /> : null}
      {mcpOpen ? (
        <section className={titleBar ? "pb-mcp-sheet pb-sheet-top" : "pb-mcp-sheet"} role="dialog" aria-modal="false" aria-labelledby="pb-mcp-title">
          <div className="pb-mcp-head">
            <h2 id="pb-mcp-title">{translate("mcp.title")}</h2>
            <button type="button" className="pb-close" onClick={() => setMcpOpen(false)} aria-label={translate("mcp.close")}>×</button>
          </div>
          <p className="pb-muted">{translate("mcp.description")}</p>
          {mcpServers.map((server) => (
            <div className="pb-mcp-server" key={server.name}>
              <div><strong>{server.name}</strong><code>{server.url}</code></div>
              <span>{server.token_configured ? translate("mcp.tokenSaved") : translate("mcp.noToken")}</span>
              <button type="button" className="pb-mcp-remove" disabled={mcpBusy} onClick={() => void removeMcpServer(server.name)}>{translate("mcp.remove")}</button>
            </div>
          ))}
          <form className="pb-mcp-form" onSubmit={addMcpServer}>
            <label>{translate("mcp.name")}<input required maxLength={48} pattern="[a-z][a-z0-9_-]*[a-z0-9]|[a-z]" value={mcpName} onChange={(event) => setMcpName(event.target.value)} /></label>
            <label>{translate("mcp.url")}<input required type="url" placeholder="https://example.com/mcp" value={mcpUrl} onChange={(event) => setMcpUrl(event.target.value)} /></label>
            <label>{translate("mcp.token")}<input type="password" autoComplete="new-password" value={mcpToken} onChange={(event) => setMcpToken(event.target.value)} /></label>
            <div className="pb-actions"><button type="submit" disabled={mcpBusy}>{translate("mcp.add")}</button></div>
          </form>
          {mcpError && <p className="pb-error" role="alert">{mcpError}</p>}
        </section>
      ) : null}
      {status?.status === "ready" ? (
        <iframe className="pb-app" src={URL} title="OpenMausBot" allow="clipboard-read; clipboard-write; microphone; camera; fullscreen"
          onLoad={frameLoaded} onError={frameLoaded} />
      ) : null}
    </div>
  );
}
