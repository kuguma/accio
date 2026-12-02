"""Windows UI E2E: independent native text events against real saved indexes."""
import argparse
import csv
import ctypes as c
from ctypes import wintypes as w
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time

from resident_probe import bench_search, thread_priorities, windows, u


class KeyboardInput(c.Structure):
    _fields_ = [("vk", w.WORD), ("scan", w.WORD), ("flags", w.DWORD),
                ("time", w.DWORD), ("extra", c.c_size_t)]


class InputData(c.Union):
    _fields_ = [("keyboard", KeyboardInput), ("padding", c.c_byte * 32)]


class Input(c.Structure):
    _fields_ = [("type", w.DWORD), ("data", InputData)]


u.SetForegroundWindow.argtypes = [w.HWND]
u.GetForegroundWindow.restype = w.HWND
u.SendInput.argtypes = [w.UINT, c.POINTER(Input), c.c_int]
u.SendNotifyMessageW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM]


def send_key(hwnd, ch=None, vk=0):
    if u.GetForegroundWindow() != hwnd:
        raise RuntimeError("Probe window lost foreground; refusing to type into another application")
    scan, flags = (ord(ch), 4) if ch is not None else (0, 0)
    events = (Input * 2)()
    for event, up in zip(events, [0, 2]):
        event.type = 1
        event.data.keyboard = KeyboardInput(vk, scan, flags | up, 0, 0)
    if u.SendInput(2, events, c.sizeof(Input)) != 2:
        raise c.WinError()


def percentile(values, p):
    return sorted(values)[min(len(values) - 1, int((len(values) - 1) * p))]


def main():
    parser = argparse.ArgumentParser(__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--cache", type=Path, default=Path(os.environ["LOCALAPPDATA"]) / "accio")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--commit")
    parser.add_argument("--cycles", type=int, default=3)
    parser.add_argument("--screenshot", action="store_true")
    parser.add_argument("--floating", action="store_true")
    parser.add_argument("--scripted", action="store_true", help="egui events instead of native keys; does not verify OS input delivery")
    parser.add_argument("--sort", default="name")
    parser.add_argument("--interval-ms", type=float, default=65)
    parser.add_argument("--max-input-ms", type=float, default=100)
    parser.add_argument("--p95-input-ms", type=float, default=30)
    parser.add_argument("--p95-render-ms", type=float, default=60)
    args = parser.parse_args()
    args.output = args.output.resolve()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    trace_path = args.output.with_suffix(".tsv")
    trace_path.unlink(missing_ok=True)
    if args.screenshot:
        args.output.with_suffix(".png").unlink(missing_ok=True)
    report = {"time": time.time(), "sha256": hashlib.sha256(args.exe.read_bytes()).hexdigest(),
              "commit": args.commit or subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
              "sort": args.sort, "floating": args.floating, "interval_ms": None if args.scripted else args.interval_ms,
              "mode": "egui-script" if args.scripted else "native-keyboard"}
    sent = []
    proc = None
    with tempfile.TemporaryDirectory(prefix="accio-typing-") as tmp:
        data = Path(tmp)
        for cache in args.cache.glob("*.accio"):
            shutil.copyfile(cache, data / cache.name)
        layout_keys = {"columns", "window_w", "window_h", "font", "font_size", "zoom"}
        layout = [line for line in (args.cache / "accio.ini").read_text(encoding="utf-8").splitlines()
                  if line.partition("=")[0] in layout_keys]
        report["layout"] = layout
        (data / "accio.ini").write_text("\n".join(layout) + f"\nlang=en\npinned={int(not args.floating)}\nsort={args.sort}\n", encoding="utf-8")
        ready = args.output.with_suffix(".ready")
        ready.unlink(missing_ok=True)
        commands = ["wait-ms:12000"]
        scripted_query = ""
        for _ in range(args.cycles):
            for word in ["windows", "report", "ext:pdf", "accio_typing_no_match_92", "日本語"]:
                if scripted_query:
                    commands.append("key:Escape")
                commands.extend(f"text:{ch}" for ch in word)
                commands.append("wait-ms:1000" if word == "windows" else "wait-ms:550")
                commands.extend("key:Backspace" for _ in range(min(3, len(word))))
                commands.append("wait-ms:250")
                scripted_query = word[:-min(3, len(word))]
        if scripted_query:
            commands.append("key:Escape")
        commands.extend(f"text:{ch}" for ch in "report")
        commands.append("wait-ms:1500")
        if args.screenshot:
            commands.extend([f"shot:{args.output.with_suffix('.png')}", "wait:5"])
        commands.extend([f"dump:{ready}", "wait:10000000", "exit"])
        env = dict(os.environ, ACCIO_NO_ELEVATE="1", ACCIO_DATA_DIR=str(data),
                   ACCIO_UI_TRACE=str(trace_path),
                   ACCIO_UI_SCRIPT=";".join(commands) if args.scripted else "wait:10000000;exit")
        try:
            proc = subprocess.Popen([str(args.exe.resolve()), "-instance", "typing-probe"], env=env)
            if args.scripted:
                deadline = time.monotonic() + 180
                while not ready.is_file():
                    if proc.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError("scripted UI did not complete")
                    for window, cls, _, _ in windows(proc.pid):
                        if cls == "Window Class":
                            u.SendNotifyMessageW(window, 0xF, 0, 0)
                    time.sleep(.016)
            else:
                # Loading and name-order warmup are measured separately from steady-state typing.
                deadline = time.monotonic() + 35
                hwnd = None
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        raise RuntimeError(f"unexpected exit {proc.returncode}")
                    hwnd = next((h for h, cls, _, vis in windows(proc.pid) if cls == "Window Class" and vis), None)
                    if hwnd:
                        break
                    time.sleep(.1)
                if not hwnd:
                    raise RuntimeError("UI window did not appear")
                time.sleep(12)
                u.SetForegroundWindow(hwnd)
                if u.GetForegroundWindow() != hwnd:
                    current = c.windll.kernel32.GetCurrentThreadId()
                    foreground = u.GetWindowThreadProcessId(u.GetForegroundWindow(), None)
                    u.AttachThreadInput(current, foreground, True)
                    try:
                        u.SetForegroundWindow(hwnd)
                    finally:
                        u.AttachThreadInput(current, foreground, False)
                time.sleep(.2)
                query = ""
                def text(ch, query):
                    stamp = time.time() * 1000
                    send_key(hwnd, vk=8) if ch == "\b" else send_key(hwnd, ch)
                    sent.append({"time_ms": stamp, "query": query})
                def clear():
                    if not query:
                        return
                    send_key(hwnd, vk=0x1B)
                    time.sleep(.35)
                for cycle in range(args.cycles):
                    for word in ["windows", "report", "ext:pdf", "accio_typing_no_match_92", "日本語"]:
                        clear()
                        query = ""
                        for ch in word:
                            query += ch
                            text(ch, query)
                            time.sleep(args.interval_ms / 1000)
                        hold_ms = 1000 if word == "windows" else 550
                        sent[-1]["hold_ms"] = hold_ms
                        time.sleep(hold_ms / 1000)
                        for _ in range(min(3, len(word))):
                            query = query[:-1]
                            text("\b", query)
                            time.sleep(args.interval_ms / 1000)
                        sent[-1]["hold_ms"] = 250
                        time.sleep(.25)
                clear()
                query = ""
                for ch in "report":
                    query += ch
                    text(ch, query)
                    time.sleep(args.interval_ms / 1000)
                sent[-1]["hold_ms"] = 1500
                time.sleep(1.5)
            report["queries"] = bench_search("typing-probe")
            report["threads"] = thread_priorities(proc.pid)
            report["windows"] = [(cls, title, vis) for _, cls, title, vis in windows(proc.pid)]
            if args.screenshot and not args.scripted:
                rect = w.RECT()
                u.GetWindowRect.argtypes = [w.HWND, c.POINTER(w.RECT)]
                u.GetWindowRect(hwnd, c.byref(rect))
                shot = str(args.output.with_suffix(".png")).replace("'", "''")
                script = f"""Add-Type -AssemblyName System.Drawing
$b = [Drawing.Bitmap]::new({rect.right - rect.left}, {rect.bottom - rect.top})
$g = [Drawing.Graphics]::FromImage($b)
$g.CopyFromScreen({rect.left}, {rect.top}, 0, 0, $b.Size)
$b.Save('{shot}', [Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $b.Dispose()
"""
                subprocess.run(["pwsh", "-NoProfile", "-Command", script], check=True, timeout=15, creationflags=subprocess.CREATE_NO_WINDOW)
            subprocess.run([str(args.exe.resolve()), "-instance", "typing-probe", "-exit"], env=env, check=True, timeout=10)
            proc.wait(timeout=30)
            report["exit_code"] = proc.returncode
            if args.screenshot and not args.output.with_suffix(".png").is_file():
                raise RuntimeError("UI screenshot was not saved")
        finally:
            if proc and proc.poll() is None:
                proc.kill()
                proc.wait(timeout=10)
            log = data / "accio.log"
            if log.exists():
                args.output.with_suffix(".log").write_bytes(log.read_bytes())
    frames = list(csv.DictReader(trace_path.open(encoding="utf-8"), delimiter="\t"))
    for frame in frames:
        for key in ["time_ms", "frame_ms", "search_ms"]:
            frame[key] = float(frame[key])
    updates = [f for f in frames if f.get("kind", "update") == "update"]
    rendered = [f for f in frames if f.get("kind") == "rendered"]
    if args.scripted:
        previous = ""
        for frame in updates:
            if frame["query"] != previous:
                previous = frame["query"]
                if previous:
                    event = {"time_ms": frame["time_ms"] - frame["frame_ms"], "query": previous}
                    if previous in ["windows", "report", "ext:pdf", "accio_typing_no_match_92", "日本語"]:
                        event["hold_ms"] = 1000 if previous == "windows" else 550
                    sent.append(event)
    latencies, missed, responses, unsettled, render_times, unrendered = [], [], [], [], [], []
    for i, event in enumerate(sent):
        end = sent[i + 1]["time_ms"] if i + 1 < len(sent) else float("inf")
        frame = next((f for f in updates if event["time_ms"] <= f["time_ms"] < end and f["query"] == event["query"]), None)
        drawn = next((f for f in rendered if event["time_ms"] <= f["time_ms"] < end and f["query"] == event["query"]), None)
        if drawn:
            render_times.append(drawn["time_ms"] - event["time_ms"])
        else:
            unrendered.append(event)
        if frame:
            latencies.append(frame["time_ms"] - event["time_ms"])
            settled = next((f for f in rendered if frame["time_ms"] <= f["time_ms"] < end and f["query"] == event["query"] and f["busy"] == "false" and f["result"] != frame["result"]), None)
            if settled:
                responses.append(settled["time_ms"] - event["time_ms"])
            if event.get("hold_ms") and (not settled or settled["time_ms"] - event["time_ms"] > event["hold_ms"]):
                unsettled.append(event)
        else:
            missed.append(event)
    final = next((f for f in reversed(updates) if f["query"] == "report" and f["busy"] == "false"), None)
    correct = final is not None and int(final["total"]) == report["queries"]["report"]["hits"]
    report.update(events=len(sent), missed=missed, unrendered=unrendered, unsettled=unsettled, final_count_correct=correct,
                  render_roundtrip_ms={"p95": percentile(render_times, .95) if render_times else None, "max": max(render_times) if render_times else None},
                  input_ms={"median": statistics.median(latencies) if latencies else None, "p95": percentile(latencies, .95) if latencies else None, "max": max(latencies) if latencies else None},
                  frame_ms={"p95": percentile([f["frame_ms"] for f in updates], .95), "max": max(f["frame_ms"] for f in frames)},
                  search_visible_ms={"samples": len(responses), "median": statistics.median(responses) if responses else None, "p95": percentile(responses, .95) if responses else None},
                  slow_frames=sorted(frames, key=lambda f: f["frame_ms"], reverse=True)[:10], sent=sent)
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps({k: v for k, v in report.items() if k not in ["sent", "slow_frames", "missed", "threads", "windows"]}, indent=2))
    if (missed or unrendered or unsettled or not correct or not latencies or max(latencies) > args.max_input_ms
            or not render_times or max(render_times) > args.max_input_ms
            or report["input_ms"]["p95"] > args.p95_input_ms
            or report["render_roundtrip_ms"]["p95"] > args.p95_render_ms or report["exit_code"] != 0):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
