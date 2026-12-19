import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { sendRunControl } from "../api";
import { useI18n } from "../i18n";

type Props = {
  sampleRate: number;
  visible: boolean;
  run: number | null;
  busy: boolean;
  enabled: boolean;
  running: boolean;
  error: string | null;
  change: (on: boolean) => void;
};
type Slot = { id: number; name: string; path: string; latency: number; bypass: boolean; editor: boolean };
type Rack = { bypass: boolean; plugins: Slot[] };
type Reply = { type: string; run_id: number; request: number; id: number; ok: boolean; result: unknown; error?: string };
type Pending = { request: number; cmd: string; timer: number };
let serial = 0;

export function EffectsPage({ sampleRate, visible, run, busy, enabled, running, error, change }: Props) {
  const zh = useI18n().lang === "zh";
  const [waiting, setWaiting] = useState(false);
  return (
    <div className="page engine fx">
      <div className="fx-line">
        <strong>VST3</strong>
        <button disabled={busy || waiting} aria-pressed={enabled} onClick={() => change(!enabled)}>
          {enabled ? (zh ? "VST3 插件已启用" : "VST3 PLUGINS ACTIVE") : (zh ? "VST3 插件已关闭" : "VST3 PLUGINS OFF")}
        </button>
      </div>
      {run === null ? (
        <div className="ecard">
          <div className="eh"><strong>{zh ? "麦克风 → 回声消除 → 效果 → 输出" : "MIC → AEC → VST3 → OUT"}</strong></div>
          <p className="pnote">{enabled
            ? running ? (zh ? "正在连接…" : "Connecting…") : (zh ? "音频已停止。" : "Audio stopped.")
            : zh ? "启用会启动或重启音频，并恢复已保存的效果链。仅添加可信插件。"
                 : "Enabling starts or restarts audio and restores the saved chain. Only add trusted plugins."}</p>
          {enabled && !running && <button disabled={busy} onClick={() => change(true)}>{zh ? "启动音频" : "Start audio"}</button>}
          {error && <p role="alert">{error}</p>}
        </div>
      ) : <LiveRack sampleRate={sampleRate} key={run} run={run} visible={visible} busy={busy} report={setWaiting} />}
    </div>
  );
}

function LiveRack({ sampleRate, run, visible, busy, report }: {
  sampleRate: number; run: number; visible: boolean; busy: boolean; report: (waiting: boolean) => void;
}) {
  const zh = useI18n().lang === "zh";
  const [rack, setRack] = useState<Rack>();
  const [files, setFiles] = useState<string[]>();
  const [path, setPath] = useState("");
  const [message, setMessage] = useState("");
  const [error, setError] = useState("");
  const [ready, setReady] = useState(false);
  const [waiting, setWaiting] = useState(false);
  const pending = useRef<Pending>();
  const scanned = useRef(false);
  const locked = busy || waiting || !ready;

  function finish() {
    clearTimeout(pending.current?.timer);
    pending.current = undefined;
    setWaiting(false);
    report(false);
  }

  function send(cmd: string, args: { id?: number; [key: string]: unknown } = {}) {
    if (pending.current) return;
    const request = ++serial;
    setWaiting(true);
    report(true);
    setError("");
    setMessage("");
    const fail = (reason: unknown) => {
      if (pending.current?.request !== request) return;
      finish();
      setError(String(reason));
    };
    const timer = window.setTimeout(() => fail(zh ? "请求超时，请刷新" : "No reply. Refresh the rack."), 30000);
    pending.current = { request, cmd, timer };
    void sendRunControl(JSON.stringify({ cmd: "fx_" + cmd, request, ...args }), run).catch(fail);
  }

  // One in-flight edit; never infer effect state from the stdin write acknowledgement.
  useEffect(() => {
    let active = true;
    const subscription = listen<Reply>("echoless://status", ({ payload: e }) => {
      if (!active || e.run_id !== run) return;
      if (e.type === "fx_editor_closed") {
        setRack(old => old && ({ ...old, plugins: old.plugins.map(p => p.id === e.id ? { ...p, editor: false } : p) }));
        return;
      }
      const op = pending.current;
      if (!op || e.type !== "fx_reply" || e.request !== op.request) return;
      finish();
      if (!e.ok) {
        setError(e.error || op.cmd);
        return;
      }
      switch (op.cmd) {
        case "list":
        case "bypass":
          setRack(e.result as Rack);
          if (op.cmd === "list" && !scanned.current) {
            scanned.current = true;
            send("scan");
          }
          break;
        case "scan": {
          const paths = e.result as string[];
          setFiles(paths);
          setPath(paths[0] ?? "");
          break;
        }
        case "save":
          setMessage(zh ? "已保存" : "Saved");
          break;
        default:
          send("list");
      }
    });
    void subscription.then(() => { if (active) setReady(true); }, e => setError(String(e)));
    return () => {
      active = false;
      clearTimeout(pending.current?.timer);
      pending.current = undefined;
      report(false);
      void subscription.then(off => off(), () => {});
    };
  }, [run, report]);

  useEffect(() => {
    if (ready && visible && !pending.current) send("list");
  }, [ready, visible]);

  const samples = rack && !rack.bypass
    ? rack.plugins.reduce((sum, plugin) => sum + (plugin.bypass ? 0 : plugin.latency), 0)
    : 0;
  const latencyMs = rack && sampleRate > 0 ? (samples * 1000 / sampleRate).toFixed(2) : "–";

  return <>
    <div className="fx-line">
      <button disabled={locked} onClick={() => send("scan")}>{zh ? "扫描" : "Scan VST3"}</button>
      <select aria-label="VST3" disabled={locked || !files?.length} value={path} title={path} onChange={e => setPath(e.target.value)}>
        {!files?.length && <option value="">{files ? (zh ? "未找到插件" : "No plugins found") : "Common Files / VST3"}</option>}
        {files?.map(f => <option key={f} value={f}>{f.split(/[\\/]/).pop()} · {f}</option>)}
      </select>
      <button disabled={locked || !path} onClick={() => send("add", { path })}>+ {zh ? "添加" : "Add"}</button>
    </div>
    <div className="fx-line">
      <strong>{zh ? "总延迟" : "TOTAL LATENCY"} / {latencyMs} ms</strong>
      <button disabled={locked || !rack} aria-pressed={rack?.bypass} onClick={() => send("bypass", { enabled: !rack?.bypass })}>
        {zh ? "全部旁通" : "Bypass all"}
      </button>
      <button disabled={locked} onClick={() => send("list")}>{zh ? "刷新" : "Refresh"}</button>
      <button disabled={locked || !rack} onClick={() => send("save")}>{zh ? "保存" : "Save"}</button>
    </div>
    {error && <div role="alert">{error}</div>}
    {(waiting || message) && <div role="status">{waiting ? (zh ? "处理中…" : "Working…") : message}</div>}
    {rack?.plugins.length === 0 && <div className="ecard pnote">{zh ? "效果链为空。选择插件并添加。" : "No effects. Choose a plugin and click Add."}</div>}
    {rack?.plugins.map(({ id, name, path, latency, bypass, editor }, index) =>
      <section
        className="ecard"
        key={id}
        title={zh ? "双击打开编辑器" : "Double-click to open editor"}
        onDoubleClick={event => {
          if (locked || editor || (event.target as Element).closest("button")) return;
          send("open_editor", { id });
        }}
      >
        <div className="fx-line">
          <b>{String(index + 1).padStart(2, "0")}</b>
          <strong
            title={path + (zh ? " · 双击打开编辑器" : " · Double-click to open editor")}
            tabIndex={0}
            onKeyDown={event => {
              if (event.key === "Enter" && !event.repeat && !locked && !editor)
                send("open_editor", { id });
            }}
          >{name}</strong>
          <span>{latency} {zh ? "采样" : "samples"}</span>
          <button aria-label={zh ? "上移" : "Move up"} disabled={locked || !index} onClick={() => send("move", { id, index: index - 1 })}>↑</button>
          <button aria-label={zh ? "下移" : "Move down"} disabled={locked || index === rack.plugins.length - 1} onClick={() => send("move", { id, index: index + 1 })}>↓</button>
        </div>
        <div className="fx-line">
          <button disabled={locked} aria-pressed={!bypass} onClick={() => send("set_enabled", { id, enabled: bypass })}>
            {bypass ? (zh ? "旁通" : "Bypassed") : (zh ? "开启" : "On")}
          </button>
          <button disabled={locked} onClick={() => send("remove", { id })}>{zh ? "移除" : "Remove"}</button>
        </div>
      </section>
    )}
  </>;
}
