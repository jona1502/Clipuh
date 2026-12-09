"""Per-second GPU engine use of the `skip_repeat_check` example (Windows).

  python scripts/perf/skip_gpu.py EXE SKIP PATTERN [SECONDS]

Runs `skip_repeat_check realtime=1 skip=SKIP pattern=PATTERN` (60 fps, so one
slot is 1/60 s) and prints the process' Video Codec and 3D utilisation once
per second, together with what the pattern did in that second (`move`,
`static`). Used to compare skip=0 (every repeat re-encoded, the old
behaviour) with skip=1 under the same paced load; the percentages are relative
to the engine's current clock, so compare runs of one session.
"""
import csv
import io
import re
import subprocess
import sys
import threading


def main():
    exe, skip, pattern = sys.argv[1:4]
    seconds = int(sys.argv[4]) if len(sys.argv) > 4 else 0
    parts = [(kind, int(count)) for kind, count in (p.split(":") for p in pattern.split(","))]
    total = sum(count for _, count in parts) // 60 + 1
    seconds = seconds or total
    proc = subprocess.Popen(
        [exe, "realtime=1", f"skip={skip}", f"pattern={pattern}", "profile=quality"],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace",
    )
    lines = []
    threading.Thread(target=lambda: [lines.append(l.rstrip()) for l in proc.stdout], daemon=True).start()
    out = subprocess.run(
        ["typeperf", r"\GPU Engine(*)\Utilization Percentage", "-si", "1", "-sc", str(seconds)],
        capture_output=True, text=True, errors="replace",
    ).stdout
    proc.wait()
    rows = [r for r in csv.reader(io.StringIO(out)) if len(r) > 1]
    header, data = rows[0], rows[1:]
    cols = []
    for name in header[1:]:
        m = re.search(r"pid_(\d+)_.*engtype_([^)\\]+)", name)
        cols.append((int(m.group(1)), m.group(2)) if m else None)
    phase = [kind for kind, count in parts for _ in range(count // 60)]
    print(f"skip={skip} pattern={pattern}")
    print("sec phase   VideoCodec%  3D%")
    series = {}
    for second, row in enumerate(data):
        video = d3 = 0.0
        for col, cell in zip(cols, row[1:]):
            if col and col[0] == proc.pid:
                try:
                    value = float(cell)
                except ValueError:
                    continue
                if "Video Codec" in col[1] or "VideoEncode" in col[1]:
                    video += value
                elif col[1] == "3D":
                    d3 += value
        kind = phase[second] if second < len(phase) else "-"
        series.setdefault(kind, []).append(video)
        print(f"{second:3d} {kind:7s} {video:8.2f} {d3:8.2f}")
    for kind, values in series.items():
        # Drop the first two seconds of each phase kind (ramp up).
        steady = values[2:] or values
        print(f"MEAN {kind}: {sum(steady) / len(steady):.2f} % video codec (n={len(steady)})")
    print("\n".join(l for l in lines if "skip pictures" in l or "wall" in l))


if __name__ == "__main__":
    main()
