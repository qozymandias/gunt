#!/usr/bin/env python3
"""Spike T2 harness: drives a real `nvim --remote-ui` client in a pty through each quit command and checks
whether the shared server survived, whether the UI detached, and what reached disk.

Usage: spikes/quit-override-test.py <candidate.lua> <config> [case name substring]
  clean     nvim --clean
  user      your normal config, plus cases for the author's own quit mappings
  any name  the config selected by the environment (NVIM_APPNAME, XDG_*), e.g. an isolated LazyVim
"""

import fcntl
import os
import pty
import re
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time

QUERY = re.compile(rb"\x1b\[c|\x1b\]1[01];\?(?:\x07|\x1b\\)|\x1b\[5n|\x1b\[\?(\d+)\$p|\x1b\[\?u")

MOD = "edit a.txt | call setline(1, 'changed')"
UNMOD = "edit a.txt"
# A missing directory is not enough: some configs (LazyVim) create it on write.
READONLY = "edit ro/b.txt | call setline(1, 'x')"
# a.txt modified but no longer shown.
HIDDEN = MOD + " | edit b.txt"
# Cases that exercise the author's own mappings; every other case runs under any config.
USER_ONLY = ("user",)

# A modified split over a.txt modified.
SPLIT = MOD + " | split | edit b.txt"

# name, configs, setup ex command, keys (a string, or a tuple of chunks sent a second apart), expected
# (detached, server alive, a.txt content, window count, modified writable buffers, text left in unnamed buffers,
# other files written, a.txt buffer text, window layout kept); None or a missing trailing field is not checked
CASES = [
    (":q unmodified", ("clean", "user"), UNMOD, ":q\r", (True, True, "orig", 1)),
    (":quit unmodified", ("clean", "user"), UNMOD, ":quit\r", (True, True, "orig", 1)),
    (":q modified refuses", ("clean", "user"), MOD, ":q\r", (False, True, "orig", 1, "a.txt")),
    (":q! modified discards", ("clean", "user"), MOD, ":q!\r", (True, True, "orig", 1, "", None, "", "orig")),
    ("ZQ modified discards", ("clean", "user"), MOD, "ZQ", (True, True, "orig", 1, "", None, "", "orig")),
    (":qa! modified discards", ("clean", "user"), MOD, ":qa!\r", (True, True, "orig", 1, "", None, "", "orig")),
    ("vim.cmd('q!') modified stops server", ("clean", "user"), MOD, ":lua vim.cmd('q!')\r",
     (False, False, "orig", None)),
    (":wq modified", ("clean", "user"), MOD, ":wq\r", (True, True, "changed", 1)),
    (":x modified", ("clean", "user"), MOD, ":x\r", (True, True, "changed", 1)),
    ("ZZ modified", ("clean", "user"), MOD, "ZZ", (True, True, "changed", 1)),
    ("ZQ unmodified", ("clean", "user"), UNMOD, "ZQ", (True, True, "orig", 1)),
    (":qa unmodified", ("clean", "user"), UNMOD, ":qa\r", (True, True, "orig", 1)),
    (":qa modified refuses", ("clean", "user"), MOD, ":qa\r", (False, True, "orig", 1)),
    (":wqa modified", ("clean", "user"), MOD, ":wqa\r", (True, True, "changed", 1)),
    (":xa modified", ("clean", "user"), MOD, ":xa\r", (True, True, "changed", 1)),
    (":wqa write fails", ("clean", "user"), READONLY, ":wqa\r",
     (False, True, "orig", 1)),
    (":qa two windows keeps both", ("clean", "user"), UNMOD + " | split", ":qa\r", (True, True, "orig", 2)),
    (":q two windows closes one", ("clean", "user"), UNMOD + " | split", ":q\r", (False, True, "orig", 1)),
    (":q in cmdline window", ("clean", "user"), UNMOD, "q::q\r", (False, True, "orig", 1)),
    (":wq write fails", ("clean", "user"), READONLY, ":wq\r",
     (False, True, "orig", 1)),
    (":q! with a hidden modified buffer refuses", ("clean", "user"), HIDDEN, ":q!\r",
     (False, True, "orig", 1, "a.txt")),
    (":q! modified unnamed buffer discards", ("clean", "user"), "enew | call setline(1, 'scratch')", ":q!\r",
     (True, True, "orig", 1, "", "")),
    (":echo 0 | wqa modified", ("clean", "user"), MOD, ":echo 0 | wqa\r", (True, True, "changed", 1, "")),
    ("autowriteall :q modified", ("clean", "user"), MOD + " | set autowriteall", ":q\r",
     (True, True, "changed", 1, "")),
    ("autowriteall :qa modified", ("clean", "user"), MOD + " | set autowriteall", ":qa\r",
     (True, True, "changed", 1, "")),
    ("autowriteall ZZ hidden modified", ("clean", "user"), HIDDEN + " | set autowriteall", "ZZ",
     (True, True, "changed", 1, "")),
    ("autowriteall and 'confirm' :q modified writes without asking", ("clean", "user"),
     MOD + " | set autowriteall confirm", ":q\r", (True, True, "changed", 1, "")),
    (":confirm q modified, yes", ("clean", "user"), MOD, (":confirm q\r", "y"), (True, True, "changed", 1, "")),
    (":confirm q modified, cancel", ("clean", "user"), MOD, (":confirm q\r", "c"),
     (False, True, "orig", 1, "a.txt")),
    ("'confirm' :qa modified, no", ("clean", "user"), MOD + " | set confirm", (":qa\r", "n"),
     (True, True, "orig", 1, "", None, "", "orig")),
    ("'confirm' :wqa read-only buffer, no", ("clean", "user"), MOD + " | setlocal readonly | set confirm",
     (":wqa\r", "n"), (False, True, "orig", 1, "a.txt")),
    (":confirm wqa read-only buffer, yes", ("clean", "user"), MOD + " | setlocal readonly",
     (":confirm wqa\r", "y"), (True, True, "changed", 1, "")),
    (":confirm q read-only buffer, yes", ("clean", "user"), MOD + " | setlocal readonly",
     (":confirm q\r", "y"), (True, True, "changed", 1, "")),
    (":confirm q unnamed buffer, yes saves as Untitled", ("clean", "user"), "enew | call setline(1, 'scratch')",
     (":confirm q\r", "y"), (True, True, "orig", 1, "", "", "Untitled=scratch")),
    (":confirm qa two modified, save all", ("clean", "user"), HIDDEN + " | call setline(1, 'b')",
     (":confirm qa\r", "s"), (True, True, "changed", 1, "", None, "b.txt=b")),
    (":confirm qa save all skips a read-only buffer, which is asked about next", ("clean", "user"),
     "edit b.txt | call setline(1, 'b') | setlocal readonly | " + MOD, (":confirm qa\r", "s", "n"),
     (True, True, "changed", 1, "", None, "")),
    ("autowriteall and 'confirm' :q, cancel on unnamed buffer leaves hidden one unwritten", ("clean", "user"),
     MOD + " | enew | call setline(1, 'scratch') | set autowriteall confirm", (":q\r", "c"),
     (False, True, "orig", 1, None, "scratch")),
    (":q! | q over a modified buffer refuses", ("clean", "user"), SPLIT, ":q! | q\r",
     (False, True, "orig", 1, "a.txt", None, None, "changed")),
    ("mapped :q! then vim.cmd('q') refuses", ("clean", "user"),
     SPLIT + " | nnoremap gX :q!<CR>:lua vim.cmd('q')<CR>", "gX",
     (False, True, "orig", 1, "a.txt", None, None, "changed")),
    (":qa keeps a resized layout", ("clean", "user"), UNMOD + " | split | resize 5", ":qa\r",
     (True, True, "orig", 2, None, None, None, None, True)),
    (":q with winminheight too large to split", ("clean", "user"),
     UNMOD + " | set winheight=30 winminheight=30", ":q\r", (True, True, "orig", 1)),
    ("<leader>q (vim.cmd)", USER_ONLY, UNMOD, " q", (True, True, "orig", 1)),
    ("<leader>wq (:wq! map)", USER_ONLY, MOD, " wq", (True, True, "changed", 1)),
    ("ZX (:qa map)", USER_ONLY, UNMOD, "ZX", (True, True, "orig", 1)),
]


def rpc(sock, expr):
    # With a tty on stdin or stderr, `--remote-expr` starts a TUI and its value never reaches stdout.
    result = subprocess.run(["nvim", "--server", sock, "--remote-expr", expr], stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=5)
    return result.stdout.decode().strip() if result.returncode == 0 else None


def answer_queries(fd, data):
    for match in QUERY.finditer(data):
        seq = match.group(0)
        if seq == b"\x1b[c":
            os.write(fd, b"\x1b[?62;22c")
        elif seq.startswith(b"\x1b]1"):
            os.write(fd, seq[:5] + b"rgb:0000/0000/0000\x1b\\")
        elif seq == b"\x1b[5n":
            os.write(fd, b"\x1b[0n")
        elif seq == b"\x1b[?u":
            os.write(fd, b"\x1b[?0u")
        else:
            os.write(fd, b"\x1b[?" + match.group(1) + b";0$y")


def pump(fd, seconds, until_exit_pid=None):
    """Reads and answers terminal output for up to `seconds`; returns the child's exit code if it exited."""
    deadline = time.time() + seconds
    while time.time() < deadline:
        if until_exit_pid is not None:
            pid, status = os.waitpid(until_exit_pid, os.WNOHANG)
            if pid:
                return os.waitstatus_to_exitcode(status)
        ready, _, _ = select.select([fd], [], [], 0.05)
        if ready:
            try:
                data = os.read(fd, 65536)
            except OSError:
                continue
            answer_queries(fd, data)
    return None


# Unnamed buffers show as [No Name] so a dirty one is not mistaken for none at all.
PROBE = """
GuntProbe = {}
local function bufs(pred)
    return vim.iter(vim.api.nvim_list_bufs()):filter(pred)
end
function GuntProbe.modified()
    return table.concat(bufs(function(b)
        return vim.bo[b].modified and (vim.bo[b].buftype == "" or vim.bo[b].buftype == "acwrite")
    end):map(function(b)
        local name = vim.fn.bufname(b)
        return name == "" and "[No Name]" or name
    end):totable(), " ")
end
function GuntProbe.unnamed_text()
    return table.concat(bufs(function(b)
        return vim.api.nvim_buf_get_name(b) == "" and vim.bo[b].buftype == ""
    end):map(function(b)
        return table.concat(vim.api.nvim_buf_get_lines(b, 0, -1, false), " ")
    end):filter(function(text)
        return text ~= ""
    end):totable(), "|")
end
"""


def read(work, name):
    with open(os.path.join(work, name)) as f:
        return f.read().strip()


def run_case(candidate, config, setup, keys):
    work = tempfile.mkdtemp(prefix="gunt-quit-")
    sock = os.path.join(work, "nvim.sock")
    with open(os.path.join(work, "a.txt"), "w") as f:
        f.write("orig\n")
    with open(os.path.join(work, "probe.lua"), "w") as f:
        f.write(PROBE)
    os.mkdir(os.path.join(work, "ro"), 0o555)
    os.mkdir(os.path.join(work, "swap"))
    # Swap files go in the scratch directory, removed with it, instead of the user's swap directory.
    args = ["nvim", "--headless", "--listen", sock, "-c", f"set directory={work}/swap//"] + (
        ["--clean"] if config == "clean" else [])
    server = subprocess.Popen(args, cwd=work, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL)
    client = None
    try:
        deadline = time.time() + 15
        while rpc(sock, "v:vim_did_enter") != "1":
            if time.time() > deadline:
                raise RuntimeError("server did not start")
            time.sleep(0.1)
        rpc(sock, f"execute('luafile {candidate}')")
        rpc(sock, f"execute('luafile {work}/probe.lua')")
        rpc(sock, f"execute(\"{setup}\")")

        client, fd = pty.fork()
        if client == 0:
            os.environ["TERM"] = "xterm-256color"
            os.environ.pop("TMUX", None)
            os.execvp("nvim", ["nvim", "--remote-ui", "--server", sock])
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        pump(fd, 1.5)
        # Otherwise a client that never attached would pass every case where nothing is meant to change.
        if rpc(sock, "len(nvim_list_uis())") != "1":
            raise RuntimeError("remote UI did not attach")
        layout = rpc(sock, "winrestcmd()")
        chunks = (keys,) if isinstance(keys, str) else keys
        exit_code = None
        for n, chunk in enumerate(chunks):
            os.write(fd, chunk.encode())
            exit_code = pump(fd, 3.0 if n == len(chunks) - 1 else 1.0, until_exit_pid=client)
            if exit_code is not None:
                break
        if exit_code is not None:
            client = None
        else:
            # A refusal (E37 and friends) waits at a hit-enter prompt, which blocks RPC until dismissed.
            os.write(fd, b"\x1b")
            pump(fd, 0.5)

        alive = rpc(sock, "1") == "1"
        uis = rpc(sock, "len(nvim_list_uis())") if alive else None
        # Floats (notifications, pickers) come and go with plugins; only the layout matters here.
        wins = int(rpc(sock, "len(filter(range(1, winnr('$')), {_, n -> win_gettype(n) != 'popup'}))")) \
            if alive else None
        modified = rpc(sock, "luaeval('GuntProbe.modified()')") if alive else None
        unnamed = rpc(sock, "luaeval('GuntProbe.unnamed_text()')") if alive else None
        a_text = rpc(sock, "join(getbufline(bufnr('a.txt'), 1, '$'), ' ')") if alive else None
        layout_kept = rpc(sock, "winrestcmd()") == layout if alive else None
        errmsg = rpc(sock, "v:errmsg") if alive else None
        content = read(work, "a.txt")
        others = " ".join(f"{name}={read(work, name)}" for name in sorted(os.listdir(work))
                          if name not in ("a.txt", "probe.lua", "nvim.sock", "ro", "swap"))
        detached = exit_code == 0 and alive and uis == "0"
        return ((detached, alive, content, wins, modified, unnamed, others, a_text, layout_kept),
                f"exit={exit_code} uis={uis} {errmsg or ''}")
    finally:
        if client:
            os.kill(client, 9)
            os.waitpid(client, 0)
        server.kill()
        server.wait()
        shutil.rmtree(work, ignore_errors=True)


def main():
    candidate, config = os.path.abspath(sys.argv[1]), sys.argv[2]
    only = sys.argv[3] if len(sys.argv) > 3 else ""
    print(f"candidate: {os.path.basename(candidate)}  config: {config}")
    print("| Case | Detached | Server alive | a.txt | Windows | Modified | Unnamed text | Other files | a.txt buffer "
          "| Layout kept | Expected | Diagnostics |")
    print("|------|----------|--------------|-------|---------|----------|--------------|-------------|--------------"
          "|-------------|----------|-------------|")
    failures = 0
    for name, configs, setup, keys, expected in CASES:
        if configs == USER_ONLY and config != "user" or only not in name:
            continue
        actual, errmsg = run_case(candidate, config, setup, keys)
        ok = all(e is None or e == a for e, a in zip(expected, actual))
        failures += not ok
        print(f"| {name} | {' | '.join(str(a) for a in actual)} | "
              f"{'PASS' if ok else 'FAIL ' + str(expected)} | {errmsg} |")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
