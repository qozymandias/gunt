#!/bin/sh
# Spike T1: measures the attach/detach round trip gunt depends on, in the terminal this runs in.
#
# gunt to nvim: from just before the cursor-positioning RPC to the first terminal output that contains the
# fixture's marker line (recorded by macOS `script -r`, microsecond timestamps).
# nvim to gunt: from the <leader>gg handler running to a stand-in full-screen redraw finishing after the
# remote UI client exits. gunt's real resume also refreshes git status, so this is a floor, not the total.
#
# Usage: spikes/switch-latency.sh            (your normal nvim config)
#        NVIM_ARGS=--clean spikes/switch-latency.sh
#        N=20 is the default number of round trips. Press <leader>gg in nvim each time it appears.
set -eu

if [ "$(uname)" != Darwin ]; then
    echo "switch-latency: macOS only (relies on BSD script -r timestamps)" >&2
    exit 1
fi

N=${N:-20}
NVIM_ARGS=${NVIM_ARGS:-}
work=$(mktemp -d)
sock="$work/nvim.sock"
fixture="$work/fixture.lua"
events="$work/events.log"
results="$work/results.tsv"
server=

cleanup() {
    if [ -n "$server" ]; then
        kill "$server" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT INT TERM

now() {
    perl -MTime::HiRes=time -e 'printf "%.6f\n", time'
}

# With a tty on stdin or stderr, `--remote-expr` starts a TUI and its value never reaches stdout.
rpc() {
    nvim --server "$sock" --remote-expr "$1" </dev/null 2>/dev/null
}

perl -e 'for (1..200) { print $_ == 100 ? "-- GUNT_SPIKE_MARKER line 100\n" : "local x$_ = $_\n" }' >"$fixture"

cat >"$work/setup.lua" <<EOF
GuntSpike = {}
local events = io.open("$events", "a")
local function log(name)
    local sec, usec = vim.uv.gettimeofday()
    events:write(string.format("%s %d.%06d\n", name, sec, usec))
    events:flush()
end
vim.api.nvim_create_autocmd("UIEnter", { callback = function() log("uienter") end })
vim.keymap.set("n", "<leader>gg", function()
    log("detach")
    vim.cmd.detach()
end, { desc = "gunt spike: detach" })
function GuntSpike.goto()
    vim.cmd.edit("$fixture")
    vim.api.nvim_win_set_cursor(0, { 100, 0 })
    vim.cmd("normal! zz")
end
EOF

# shellcheck disable=SC2086
nvim $NVIM_ARGS --headless --listen "$sock" </dev/null >/dev/null 2>&1 &
server=$!

tries=0
until [ "$(rpc 'v:vim_did_enter' || true)" = 1 ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 100 ]; then
        echo "switch-latency: nvim server did not start within 10s" >&2
        exit 1
    fi
    sleep 0.1
done
rpc "execute('luafile $work/setup.lua')" >/dev/null

# Prints the timestamp of the first output record by which the marker has been written.
first_frame() {
    perl -e '
        open my $f, "<", $ARGV[0] or die "open $ARGV[0]: $!";
        binmode $f;
        my $out = "";
        while (read($f, my $h, 24) == 24) {
            my ($len, $sec, $usec, $dir) = unpack("Q<Q<L<L<", $h);
            my $body = "";
            read($f, $body, $len) if $len;
            next unless $dir == ord("o");
            $out .= $body;
            if (index($out, "GUNT_SPIKE_MARKER") >= 0) { printf "%d.%06d\n", $sec, $usec; exit 0 }
        }
        exit 1;
    ' "$1"
}

# Clears and fills the screen the way a TUI's first draw would, then prints the time it finished.
# The drawing goes to the terminal and only the timestamp (stderr) is captured, hence the redirect order.
# shellcheck disable=SC2069
redraw() {
    perl -MTime::HiRes=time -e '
        my ($rows, $cols) = split " ", `stty size </dev/tty`;
        my $line = "~" x $cols;
        print "\e[?1049h\e[H\e[2J", join("\r\n", ($line) x $rows), "\e[H";
        STDOUT->flush;
        printf STDERR "%.6f\n", time;
        print "\e[?1049l";
    ' 2>&1 >/dev/tty
}

i=1
attempts=0
while [ "$i" -le "$N" ]; do
    attempts=$((attempts + 1))
    if [ "$attempts" -gt $((N * 2)) ]; then
        echo "switch-latency: only $((i - 1)) of $N rounds measured in $((attempts - 1)) attempts;" \
            "frame observation does not work here, so the gate fails as unmeasurable" >&2
        exit 1
    fi
    : >"$events"
    t_start=$(now)
    rpc "execute('lua GuntSpike.goto()')" >/dev/null
    script -q -r "$work/rec.bin" nvim --remote-ui --server "$sock"
    t_redrawn=$(redraw)
    t_frame=$(first_frame "$work/rec.bin" || echo none)
    t_uienter=$(awk '$1 == "uienter" { print $2; exit }' "$events")
    t_detach=$(awk '$1 == "detach" { print $2; exit }' "$events")
    if [ "$t_frame" = none ] || [ -z "$t_detach" ]; then
        echo "round $i: no marker frame or no <leader>gg detach recorded - not counted" >&2
    else
        printf '%s\t%s\t%s\t%s\t%s\n' "$t_start" "$t_frame" "$t_uienter" "$t_detach" "$t_redrawn" >>"$results"
        i=$((i + 1))
    fi
done

perl -e '
    sub ms { sprintf "%.1f", $_[0] * 1000 }
    sub stats {
        my @v = sort { $a <=> $b } @_;
        my $m = int($#v / 2);
        my $median = @v % 2 ? $v[$m] : ($v[$m] + $v[$m + 1]) / 2;
        return (ms($median), ms($v[int($#v * 0.9 + 0.5)]));
    }
    my (@to, @back, @uienter);
    print "round\tto_nvim_ms\tback_ms\tuienter_ms(diag)\n";
    my $n = 0;
    while (<>) {
        chomp;
        my ($start, $frame, $uienter, $detach, $redrawn) = split /\t/;
        $n++;
        push @to, $frame - $start;
        push @back, $redrawn - $detach;
        push @uienter, $uienter - $start if $uienter ne "";
        printf "%d\t%s\t%s\t%s\n", $n, ms($frame - $start), ms($redrawn - $detach),
            $uienter ne "" ? ms($uienter - $start) : "-";
    }
    printf "\nto_nvim  median %s ms  p90 %s ms\n", stats(@to);
    printf "back     median %s ms  p90 %s ms\n", stats(@back);
    printf "uienter  median %s ms  p90 %s ms (diagnostic)\n", stats(@uienter) if @uienter;
' "$results"
echo "terminal: ${TERM_PROGRAM:-unknown} ${TERM_PROGRAM_VERSION:-}" \
    "nvim: $(nvim --version | head -1)  args: ${NVIM_ARGS:-<user config>}"
