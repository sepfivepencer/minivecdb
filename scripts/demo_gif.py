#!/usr/bin/env python3
"""Record docs/demo.gif from a real `mvdb` session.

Every line in the GIF is real output: the script runs the commands, then
draws the transcript as a typing animation with Pillow.

    cargo build --release -p mvdb-cli
    python3 scripts/demo_gif.py target/release/mvdb docs/demo.gif
"""
import os
import shutil
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageDraw, ImageFont

COLS, ROWS = 100, 26
FONT = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
BG, FG, DIM, GREEN, CYAN, YELLOW = (24, 26, 33), (220, 223, 228), (150, 156, 166), (126, 211, 33), (97, 175, 239), (229, 192, 123)


def run_session(mvdb, repo):
    work = tempfile.mkdtemp()
    notes = os.path.join(work, "notes")
    os.makedirs(notes)
    shutil.copy(os.path.join(repo, "README.md"), notes)
    shutil.copy(os.path.join(repo, "docs", "design.md"), notes)
    shutil.copy(os.path.join(repo, "docs", "protocol.md"), notes)
    shutil.copy(os.path.join(repo, "crates", "mvdb-cli", "tests", "fixtures", "lsm.pdf"), notes)
    env = dict(os.environ, MVDB_DB="kb.mvdb")
    env.pop("MVDB_LLM", None)
    env.pop("MVDB_EMBEDDER", None)
    steps = [
        ["import", "notes/"],
        ["search", "why is recovery redo-only", "-k", "3"],
        ["search", "memtable compaction", "-k", "1"],
        ["sql", "SELECT kind, passages, title FROM documents"],
    ]
    transcript = []
    for args in steps:
        out = subprocess.run([mvdb, *args], cwd=work, env=env, capture_output=True, text=True, check=True).stdout
        transcript.append(("mvdb " + " ".join(quote(a) for a in args), out))
    server = subprocess.Popen([mvdb, "serve", "--addr", "127.0.0.1:7878"], cwd=work, env=env,
                              stderr=subprocess.PIPE, text=True)
    server.stderr.readline()
    transcript.append(("mvdb serve --addr 127.0.0.1:7878 &", ""))
    args = ["remote", "127.0.0.1:7878", "search", "binary protocol frame length", "-k", "2"]
    out = subprocess.run([mvdb, *args], cwd=work, env=env, capture_output=True, text=True, check=True).stdout
    transcript.append(("mvdb " + " ".join(quote(a) for a in args), out))
    server.kill()
    shutil.rmtree(work)
    return transcript


def quote(a):
    return f'"{a}"' if " " in a else a


def color(line):
    if line[:3].strip().rstrip(".").isdigit() and ". " in line[:4]:
        return CYAN
    if line.startswith("+") or line.startswith("|"):
        return YELLOW
    return DIM if line.startswith("   ") else FG


def render(transcript, path):
    font = ImageFont.truetype(FONT, 15)
    cw = font.getbbox("M")[2]
    lh = 20
    pad = 16
    w, h = pad * 2 + cw * COLS, pad * 2 + lh * ROWS + 28
    screen = []  # list of (text, color) lines
    frames, durations = [], []

    def frame(ms, cursor=False):
        img = Image.new("RGB", (w, h), BG)
        d = ImageDraw.Draw(img)
        d.rectangle([0, 0, w, 28], fill=(40, 43, 52))
        for i, c in enumerate([(255, 95, 86), (255, 189, 46), (39, 201, 63)]):
            d.ellipse([12 + i * 20, 9, 24 + i * 20, 21], fill=c)
        d.text((w // 2 - 60, 6), "mvdb demo", font=font, fill=DIM)
        visible = screen[-ROWS:]
        for i, (text, col) in enumerate(visible):
            y = 28 + pad + i * lh
            if text.startswith("$ "):
                d.text((pad, y), "$", font=font, fill=GREEN)
                d.text((pad + 2 * cw, y), text[2:], font=font, fill=FG)
            else:
                d.text((pad, y), text, font=font, fill=col)
        if cursor and visible:
            i = len(visible) - 1
            x = pad + cw * len(visible[-1][0])
            d.rectangle([x, 28 + pad + i * lh + 2, x + cw - 2, 28 + pad + i * lh + lh - 2], fill=FG)
        frames.append(img.quantize(colors=32, method=Image.Quantize.MEDIANCUT))
        durations.append(ms)

    for cmd, out in transcript:
        screen.append(("$ ", FG))
        frame(400, cursor=True)
        for i in range(0, len(cmd), 3):
            screen[-1] = ("$ " + cmd[: i + 3], FG)
            frame(45, cursor=True)
        frame(300, cursor=True)
        for line in out.rstrip("\n").splitlines():
            line = line if len(line) <= COLS else line[: COLS - 1] + "…"
            screen.append((line, color(line)))
        frame(2600 if out else 600)
    screen.append(("$ ", FG))
    frame(3000, cursor=True)
    frames[0].save(path, save_all=True, append_images=frames[1:], duration=durations, loop=0, optimize=True)


if __name__ == "__main__":
    mvdb = os.path.abspath(sys.argv[1])
    out = sys.argv[2]
    repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    t = run_session(mvdb, repo)
    for cmd, o in t:
        print("$", cmd)
        print(o, end="")
    render(t, out)
    print(f"wrote {out} ({os.path.getsize(out) // 1024} KB)")
