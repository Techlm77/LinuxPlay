#!/usr/bin/env python3
"""Test a LinuxPlay Flatpak bundle on the VMs of the distro lab.

For each VM: revert to its clean snapshot, boot, install the bundle the way a
user would, then run a host and a client inside the guest's own desktop
session and check that video flows. On X11 sessions the real screen is
captured as well. Nothing here makes a sound, and no VM window opens on the
owner's desktop (the lab runs them headless).

  run.py --lab /path/to/distro-lab --bundle LinuxPlay.flatpak [--out DIR] VM [VM...]
  run.py --lab /path/to/distro-lab --bundle LinuxPlay-VERSION-x86_64.AppImage --all

--bundle takes either package; each is installed the way its README section says.

The lab's own tools (lab/vm.py, lab/guest.py) do the VM handling.
"""
import argparse, json, re, sys, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
GUEST_DIR = "linuxplay-test"


def parse_kv(text):
    """KEY=VALUE lines into a dict; a repeated key becomes a list."""
    out = {}
    for line in text.splitlines():
        m = re.match(r"^([A-Z][A-Z0-9_]*)=(.*)$", line)
        if not m:
            continue
        key, value = m.groups()
        if key in out:
            out[key] = (out[key] if isinstance(out[key], list) else [out[key]]) + [value]
        else:
            out[key] = value
    return out


def stream_ok(result):
    """Did frames reach the screen? The statistics line only carries a latency
    figure once frames have been received, decoded and presented."""
    stats = result.get("STATS", "")
    fps = re.search(r"· (\d+) fps", stats)
    return bool(fps and int(fps.group(1)) >= 5 and re.search(r"Latency \d", stats) and result.get("HOST_STREAM"))


# Wheel notches `linuxplay-host input-test` sends each way.
NOTCHES = 3


class Run:
    def __init__(self, V, G, vm, out):
        self.V, self.G, self.vm, self.out = V, G, vm, out
        self.result = {"vm": vm.name, "title": vm.cfg.get("title", ""), "checks": {}, "extra_steps": [], "errors": []}

    def guest(self, *args, timeout=900):
        quoted = " ".join("'" + str(a).replace("'", "'\\''") + "'" for a in args)
        r = self.V.ssh_run(self.vm, f"bash ~/{GUEST_DIR}/guest.sh {quoted}", timeout=timeout)
        # A timed-out run hands back raw bytes.
        for name in ("stdout", "stderr"):
            if isinstance(getattr(r, name, ""), bytes):
                setattr(r, name, getattr(r, name).decode(errors="replace"))
        with open(self.out / "harness.log", "a") as log:
            log.write(f"\n===== guest.sh {' '.join(map(str, args))} (rc {r.returncode}) =====\n{r.stdout}\n{r.stderr}\n")
        kv = parse_kv(r.stdout)
        steps = kv.get("EXTRA_STEP", [])
        for step in steps if isinstance(steps, list) else [steps]:
            if step not in self.result["extra_steps"]:
                self.result["extra_steps"].append(step)
        if kv.get("ERROR"):
            self.result["errors"].append(f"{args[0]}: {kv['ERROR']}")
        return r.returncode, kv

    def check(self, name, ok, detail=""):
        self.result["checks"][name] = {"ok": bool(ok), "detail": detail}
        print(f"  {'ok  ' if ok else 'FAIL'} {name}: {detail}", flush=True)

    def shot(self, name):
        try:
            self.V.screendump(self.vm, self.out / f"{name}.png")
        except Exception as e:  # a screenshot is evidence, not a check
            self.result["errors"].append(f"screenshot {name}: {e}")

    def stream(self, capture):
        """Run host + client in the guest; screenshot while the picture is up."""
        import threading
        shot = threading.Timer(15, self.shot, args=[f"stream-{capture}"])
        shot.start()
        rc, kv = self.guest("stream", capture, timeout=120)
        shot.join()
        self.result[f"stream_{capture}"] = kv
        self.check(f"stream_{capture}", stream_ok(kv),
                   f"{kv.get('VIDEO_DRIVER', '?')} window; {kv.get('STATS', 'no statistics')[:150]}"
                   + (f" | client: {kv['CLIENT_PROBLEMS']}" if kv.get("CLIENT_PROBLEMS") else "")
                   + (f" | host: {kv['HOST_PROBLEMS']}" if kv.get("HOST_PROBLEMS") else ""))
        self.V.pull(self.vm, f"{GUEST_DIR}/*.log", self.out)

    def window(self):
        """Open the main window and screenshot it once it has started."""
        rc, kv = self.guest("window", timeout=90)
        self.shot("window")
        self.result["window"] = kv
        self.check("window", kv.get("WINDOW") == "open" and kv.get("ENGINE") == "running" and not kv.get("WINDOW_PROBLEMS"),
                   f"window {kv.get('WINDOW', '?')}, engine {kv.get('ENGINE', '?')}"
                   + (f" | {kv['WINDOW_PROBLEMS']}" if kv.get("WINDOW_PROBLEMS") else ""))
        self.guest("stop", timeout=30)

    def password(self):
        """The pairing password through the engine's API, as the window sets it."""
        rc, kv = self.guest("password", timeout=180)
        self.result["password"] = kv
        ok = (kv.get("SHORT_REFUSED") == "yes" and kv.get("SET_RC") == "0" and kv.get("START_RC") == "0"
              and kv.get("WAITING_ID") and kv.get("PIN_SHOWN") == "no" and kv.get("STATE_PASSWORD") == "yes"
              and kv.get("PAIRED") == "yes" and kv.get("FILE_MODE") == "600")
        self.check("pairing_password", ok,
                   f"short refused {kv.get('SHORT_REFUSED')}, paired {kv.get('PAIRED')}, PIN shown {kv.get('PIN_SHOWN')}, "
                   f"waiting {kv.get('WAITING_ID') or 'no'}, file mode {kv.get('FILE_MODE')}"
                   + (f" | {kv['ENGINE_PROBLEMS']}" if kv.get("ENGINE_PROBLEMS") else ""))
        self.V.pull(self.vm, f"{GUEST_DIR}/engine.log", self.out)

    def input(self, via, desktop):
        """Wheel notches from `input-test` into a full-screen probe window, through
        the portal's libei or its D-Bus calls. The portal's dialog is answered here."""
        import threading
        box = {}
        worker = threading.Thread(target=lambda: box.update(kv=self.guest("input", via, timeout=200)[1]))
        worker.start()
        self.answer_portal(worker, desktop, via)
        worker.join()
        kv = box.get("kv", {})
        self.result[f"input_{via}"] = kv
        self.V.pull(self.vm, f"{GUEST_DIR}/*-{via}.log", self.out)
        try:
            down, up = float(kv.get("WHEEL_DOWN", 0)), float(kv.get("WHEEL_UP", 0))
        except ValueError:
            down = up = 0.0
        detail = (f"{NOTCHES} notches each way arrived as {down:g} down and {up:g} up "
                  f"({kv.get('WHEEL_EVENTS', '?')} wheel events); {kv.get('INPUT_PATH_LOG') or kv.get('INPUT_SENT') or 'no path logged'}"
                  + (f" | {kv['INPUT_PROBLEMS']}" if kv.get("INPUT_PROBLEMS") else ""))
        right = abs(down - NOTCHES) < 0.25 and abs(up - NOTCHES) < 0.25
        log = (self.out / f"input-{via}.log")
        log_text = log.read_text(errors="replace") if log.exists() else ""
        view_only = re.search(r"View only: .*", log_text)
        if not kv.get("INPUT_SENT") and view_only:
            # sway, labwc and Hyprland take no input from a Flatpak: nothing to measure.
            self.result.setdefault("observations", {})[f"scroll_{via}"] = {"right": None, "detail": view_only.group(0)}
            print(f"  n/a  scroll_{via}: {view_only.group(0)}", flush=True)
            return
        if via == "dbus":
            # The old path, kept as the fallback: recorded, not required (KDE's
            # portal shrinks its notches, which is what libei fixes).
            self.result.setdefault("observations", {})["scroll_dbus"] = {"right": right, "detail": detail}
            print(f"  info scroll_dbus: {detail}", flush=True)
        else:
            self.check(f"scroll_{via}", right, detail)

    def answer_portal(self, worker, desktop, via):
        """Keep screenshots of the portal's dialog while the test waits on it, and
        answer it the way this desktop needs (KDE was authorized in advance)."""
        answer = PORTAL_ANSWERS.get(desktop)
        answered = answer is None
        start, n = time.time(), 0
        while worker.is_alive() and time.time() - start < 60:
            time.sleep(2)
            n += 1
            if n <= 8:
                self.shot(f"portal-{via}-{n}")
            if not answered:
                try:
                    answered = answer(self.V, self.vm, self.out / f"portal-{via}-answer.png")
                except Exception as e:
                    self.result["errors"].append(f"answering the portal: {e}")
                    answered = True
                if answered:
                    print(f"  answered the {desktop} share dialog", flush=True)

    def run(self, bundle, snapshot):
        V, G, vm, R = self.V, self.G, self.vm, self.result
        t0 = time.time()
        if vm.pid():
            V.stop_vm(vm)
        V.revert(vm, snapshot)
        V.start(vm)
        V.wait_ssh(vm, timeout=900)
        G.push_harness(vm)
        V.push(vm, [HERE / "guest.sh", bundle], GUEST_DIR)
        G.wait_session(vm, timeout=600)
        G.guest(vm, "prepare", timeout=120)
        _, info, _ = G.guest(vm, "info", timeout=120)
        R["system"] = {k: info.get(k, "") for k in
                       ("OS_PRETTY", "KERNEL", "DESKTOP", "DE_NAME", "DE_VERSION", "WM_NAME", "WM_VERSION", "SESSION_TYPE", "GLIBC")}
        print(f"  {info.get('OS_PRETTY')} · {info.get('DE_NAME') or info.get('DESKTOP')} {info.get('DE_VERSION', '')} · "
              f"{info.get('SESSION_TYPE')}", flush=True)
        if "GNOME" in info.get("DESKTOP", ""):
            V.send_keys(vm, "esc")  # GNOME starts in the Activities overview
            time.sleep(2)

        rc, kv = self.guest("install", bundle.name, timeout=1500)
        R["install"] = kv
        self.check("install", kv.get("INSTALL_OK") == "yes",
                   f"{kv.get('INSTALL_SECONDS', '?')} s, {kv.get('FLATPAK') or kv.get('RUNTIME', '?')}"
                   + (f"; extra steps: {'; '.join(R['extra_steps'])}" if R["extra_steps"] else ""))
        if kv.get("INSTALL_OK") != "yes":
            return
        _, facts = self.guest("facts", timeout=180)
        R["facts"] = facts
        self.check("commands", facts.get("HELP_CLIENT", "0") != "0" and facts.get("HELP_HOST", "0") != "0", "both programs answer --help")
        self.check("encoders", bool(facts.get("ENCODERS")), facts.get("ENCODERS", "none"))
        self.stream("test")
        if info.get("SESSION_TYPE") == "x11":
            self.check("x11_capture_plugin", facts.get("X11_CAPTURE") == "yes", "ximagesrc in the package")
            self.stream("x11")
        self.window()
        self.password()
        if info.get("SESSION_TYPE") == "wayland" and not args_skip_input():
            desktop = desktop_family(info.get("DESKTOP", ""))
            for via in INPUT_VIAS:
                self.input(via, desktop)
        R["uinput"] = facts.get("UINPUT", "")
        R["seconds"] = round(time.time() - t0)


def desktop_family(desktop):
    d = desktop.upper()
    return "kde" if "KDE" in d else "gnome" if "GNOME" in d else "labwc" if "LABWC" in d else d.lower()


def gnome_answer(V, vm, path):
    """GNOME's Remote Desktop dialog: switch on "Allow Remote Interaction" (off
    by default) and press Share. Both sit at fixed offsets from the blue Share
    button, the topmost accent-coloured thing on screen. False while no dialog shows."""
    from PIL import Image
    V.screendump(vm, path)
    img = Image.open(path).convert("RGB")
    w, h = img.size
    # The accent colour: GNOME's blue (#3584e4) or Ubuntu's orange (#e95420).
    blue = lambda p: (p[2] > 180 and p[0] < 90 and 100 < p[1] < 170) or (p[0] > 200 and 60 < p[1] < 120 and p[2] < 70)
    pts = [(x, y) for y in range(0, h // 2, 2) for x in range(0, w, 2) if blue(img.getpixel((x, y)))]
    if not pts:
        return False
    top = min(y for _, y in pts)
    row = [(x, y) for x, y in pts if y <= top + 30]
    sx, sy = sum(x for x, _ in row) // len(row), sum(y for _, y in row) // len(row)
    # The first switch below the button is "Allow Remote Interaction". Off:
    # a thin grey edge, a white knob (~20 px), a grey track (~20 px). On: an
    # accent track, then the white knob. Found by its colour runs on a row,
    # checked a few pixels above and below so text can't pass for one.
    def kind(p):
        if min(p) > 244:
            return "w"
        if blue(p):
            return "b"
        if max(p) - min(p) < 22 and 185 < sum(p) / 3 < 236:
            return "g"
        return "o"

    def runs(y, x0, x1):
        out = []
        for x in range(x0, x1):
            k = kind(img.getpixel((x, y)))
            if out and out[-1][0] == k:
                out[-1][2] += 1
            else:
                out.append([k, x, 1])
        return out

    def switch_on_row(y, x0, x1):
        r = runs(y, x0, x1)
        for i in range(len(r) - 2):
            (a, _, la), (b, xb, lb), (c, _, lc) = r[i], r[i + 1], r[i + 2]
            if a == "g" and la <= 6 and b == "w" and 12 <= lb <= 26 and c == "g" and 12 <= lc <= 32:
                return "off", xb + lb // 2
            if a == "b" and 10 <= la <= 32 and b == "w" and 12 <= lb <= 26 and c == "b" and lc <= 6:
                return "on", xb + lb // 2
        return None

    x0, x1 = max(0, sx - 350), min(w, sx + 90)
    found = None
    for y in range(sy + 40, min(h - 5, sy + 400)):
        hit = switch_on_row(y, x0, x1)
        if hit and switch_on_row(y - 3, x0, x1) and switch_on_row(y + 3, x0, x1):
            found = (hit[1], y + 3, hit[0])
            break
    if found and found[2] == "off":
        V.click(vm, found[0], found[1], size=(w, h))
        time.sleep(0.8)
    # The button's middle: a gradient can make its left half bluer.
    xs = [x for x, y in row]
    sx = (min(xs) + max(xs)) // 2 + 6
    V.click(vm, sx, sy, size=(w, h))
    return True


def cosmic_answer(V, vm, path):
    """COSMIC's "Allow remote control?" dialog: pick the screen, then Allow.
    The dialog sits in the middle of the screen; its title bar is dark grey."""
    from PIL import Image
    V.screendump(vm, path)
    img = Image.open(path).convert("RGB")
    w, h = img.size
    r, g, b = img.getpixel((w // 2, int(h * 0.117)))
    if not (abs(r - g) < 8 and abs(g - b) < 8 and 40 < r < 110):
        return False
    V.click(vm, w // 2, int(h * 0.586), size=(w, h))
    time.sleep(0.8)
    V.click(vm, int(w * 0.666), int(h * 0.837), size=(w, h))
    return True


def slurp_answer(V, vm, path):
    """sway's and labwc's portal has slurp ask which monitor to share: click on it."""
    if V.ssh_run(vm, "pgrep -x slurp", timeout=30).returncode != 0:
        return False
    V.screendump(vm, path)
    # Not where the last click was: the tablet reports only changes.
    x, y = 300 + int(time.time()) % 100, 300
    V.click(vm, x, y)
    return True


# How to answer the portal's screen-share dialog, per desktop. KDE needs
# nothing: the guest authorizes LinuxPlay in KDE's permission store first.
PORTAL_ANSWERS = {"gnome": gnome_answer, "cosmic": cosmic_answer, "sway": slurp_answer, "labwc": slurp_answer}


# Which input paths to test, in order (--via).
INPUT_VIAS = ["dbus", "libei"]


def args_skip_input():
    return "--no-input" in sys.argv


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--lab", required=True, type=Path, help="the distro lab's folder")
    ap.add_argument("--bundle", required=True, type=Path)
    ap.add_argument("--out", type=Path, help="where results go (default: <lab>/results-linuxplay)")
    ap.add_argument("--snapshot", default="clean")
    ap.add_argument("--all", action="store_true", help="every VM that has the snapshot")
    ap.add_argument("--keep-running", action="store_true")
    ap.add_argument("--no-input", action="store_true", help="skip the portal input (scroll) checks")
    ap.add_argument("--via", default="dbus,libei", help="input paths to test, in order (default dbus,libei)")
    ap.add_argument("vms", nargs="*")
    a = ap.parse_args()
    INPUT_VIAS[:] = [v for v in a.via.split(",") if v]

    sys.path.insert(0, str(a.lab / "lab"))
    import vm as V, guest as G  # the lab's own modules

    if any(V.VM(n).cfg.get("disk_bus") == "nvme" for n in a.vms):
        # SteamOS's disk sits on NVMe, which only its recipe knows how to
        # attach: importing it wraps the lab's QEMU arguments.
        sys.path.insert(0, str(a.lab / "lab" / "recipes"))
        import steamos  # noqa: F401
    names = a.vms or (sorted(p.name for p in (a.lab / "vms").iterdir() if (p / "vm.json").exists()) if a.all else [])
    if not names:
        ap.error("name VMs, or pass --all")
    out_root = a.out or a.lab / "results-linuxplay"
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    summary = []
    for name in names:
        vm = V.VM(name)
        if a.snapshot not in V.snapshots(vm):
            print(f"{name}: no snapshot {a.snapshot!r}, skipped", flush=True)
            continue
        out = out_root / name / stamp
        out.mkdir(parents=True)
        run = Run(V, G, vm, out)
        print(f"{name}:", flush=True)
        try:
            run.run(a.bundle.resolve(), a.snapshot)
        except Exception as e:
            run.result["errors"].append(f"{type(e).__name__}: {e}")
            print(f"  ERROR {type(e).__name__}: {e}", flush=True)
        finally:
            if not a.keep_running and vm.pid():
                try:
                    run.guest("stop", timeout=30)
                except Exception:
                    pass
                V.stop_vm(vm)
        R = run.result
        R["package"] = "AppImage" if a.bundle.suffix == ".AppImage" else "Flatpak"
        R["passed"] = bool(R["checks"]) and all(c["ok"] for c in R["checks"].values()) and not R["errors"]
        (out / "result.json").write_text(json.dumps(R, indent=2) + "\n")
        summary.append(R)
        print(f"  => {'PASSED' if R['passed'] else 'FAILED'} in {R.get('seconds', '?')} s ({out})", flush=True)
    (out_root / f"summary-{stamp}.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"\n{sum(r['passed'] for r in summary)} of {len(summary)} passed")


if __name__ == "__main__":
    main()
