import { useCallback, useEffect, useRef, useState } from "react";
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
const URL = "/api/ui/plugins/openmausbot/proxy/";
/** Status reads failing in a row before the screen shows the error (about 7 s). */
const STATUS_FAILURES_TOLERATED = 3;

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
  // An install ran in this mount: the end is a success, not a plain opening.
  const installed = useRef(false);
  // `install` or `update`: `starting` carries no mode, and the bar keeps its title.
  const mode = useRef<Status["mode"]>(undefined);
  // The install was asked for once already in this mount.
  const asked = useRef(false);
  // The app was on screen, so a later error means it stopped.
  const opened = useRef(false);

  // Status reads that failed in a row. The plugin host answers one call at a
  // time, so a read can time out behind a slow call while the app is fine:
  // one failure must not tear the app down (it reloaded, as if restarting).
  const failures = useRef(0);
  const load = useCallback(() => {
    rpc<Status>("status").then(
      (next) => {
        failures.current = 0;
        setStatus(next);
      },
      (reason: unknown) => {
        failures.current += 1;
        setStatus((current) =>
          current && current.status !== "error" && failures.current < STATUS_FAILURES_TOLERATED
            ? current
            : { status: "error", detail: reason instanceof Error ? reason.message : String(reason) },
        );
      },
    );
  }, []);
  const install = useCallback(() => {
    asked.current = true;
    rpc<{ error?: string }>("install", {}).then(
      (reply) => (reply?.error ? setStatus({ status: "error", detail: reply.error }) : load()),
      (reason: unknown) => setStatus({ status: "error", detail: reason instanceof Error ? reason.message : String(reason) }),
    );
  }, [load]);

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
  const phoneLabel = translate("access.open");
  const openPhone = useCallback(() => {
    setPhoneOpen((open) => !open);
  }, []);
  useEffect(() => {
    if (!ready) return;
    const clear = setWindowActions(
      [
        { id: "phone", label: phoneLabel, icon: "phone", active: phoneOpen },
      ],
      (id) => (id === "phone" ? openPhone() : undefined),
    );
    setTitleBar(clear !== null);
    return () => clear?.();
  }, [ready, phoneLabel, phoneOpen, openPhone]);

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
        <button type="button" className="pb-phone" onClick={() => setPhoneOpen(true)}>{translate("access.open")}</button>
      ) : null}
      {phoneOpen ? <PhoneAccess top={titleBar} onClose={() => setPhoneOpen(false)} /> : null}
      {status?.status === "ready" ? (
        <iframe className="pb-app" src={URL} title="OpenMausBot" allow="clipboard-read; clipboard-write; microphone; camera; fullscreen"
          onLoad={frameLoaded} onError={frameLoaded} />
      ) : null}
    </div>
  );
}
