"""Pixel check of software skip pictures in a clip (Windows, OpenCV/FFmpeg).

  python scripts/perf/skip_check.py CLIP.mp4 [SLOTS.txt] [--ref OTHER.mp4]

Decodes every frame of CLIP with OpenCV (FFmpeg's H.264 decoder, an
independent implementation from Media Foundation's) and reports

  * frame count, container fps, decode failures;
  * how many frames are bit-identical to the one before them;
  * with SLOTS.txt (written by the `skip_repeat_check` example: one
    `slot kind` line per slot, kind real|skip|repeat): for every `skip` slot
    whether the decoded frame is identical to the previous one. A mismatch
    means a skip picture did not decode to a copy of its predecessor.

With `--ref OTHER.mp4` (the same pattern encoded with `skip=0`) the luma PSNR
of every frame against the frame of the other clip is reported, which also
covers the real frames that follow a skip run (their POC is rewritten): a
wrong order or a corrupt picture shows as a PSNR drop. The minimum and the
frames below 30 dB are listed.

Exit status 1 on any mismatch or decode shortfall.

Needs numpy and opencv-python.
"""
import hashlib
import sys

import cv2
import numpy as np


def psnr_against(clip, other):
    a, b = cv2.VideoCapture(clip), cv2.VideoCapture(other)
    values = []
    while True:
        ok_a, fa = a.read()
        ok_b, fb = b.read()
        if not (ok_a and ok_b):
            break
        mse = np.mean((fa.astype(np.float64) - fb.astype(np.float64)) ** 2)
        values.append(99.0 if mse == 0 else 10 * np.log10(255.0**2 / mse))
    return values


def main():
    args = sys.argv[1:]
    reference = None
    if "--ref" in args:
        at = args.index("--ref")
        reference = args[at + 1]
        del args[at : at + 2]
    clip = args[0]
    slots = None
    if len(args) > 1:
        slots = [line.split()[1] for line in open(args[1]) if line.strip()]
    capture = cv2.VideoCapture(clip)
    fps = capture.get(cv2.CAP_PROP_FPS)
    declared = int(capture.get(cv2.CAP_PROP_FRAME_COUNT))
    hashes, previous, identical, max_step = [], None, [], 0
    while True:
        ok, frame = capture.read()
        if not ok:
            break
        hashes.append(hashlib.md5(frame.tobytes()).hexdigest())
        if previous is None:
            identical.append(False)
        else:
            same = hashes[-1] == hashes[-2]
            identical.append(same)
            if not same:
                max_step = max(
                    max_step, int(np.abs(frame.astype(np.int16) - previous).max())
                )
        previous = frame.astype(np.int16)
    count = len(hashes)
    print(f"{clip}: {count} frames decoded (container says {declared}), {fps:.3f} fps")
    print(
        f"frames identical to their predecessor: {sum(identical)} "
        f"({100.0 * sum(identical) / max(count, 1):.1f} %)"
    )
    failed = declared and count != declared
    if slots is not None:
        skip_slots = [i for i, kind in enumerate(slots) if kind == "skip"]
        bad = [i for i in skip_slots if i >= count or not identical[i]]
        print(
            f"skip slots: {len(skip_slots)} "
            f"(real {slots.count('real')}, hardware repeats {slots.count('repeat')}); "
            f"not identical to the previous frame: {len(bad)} {bad[:10]}"
        )
        failed = failed or bool(bad) or count != len(slots)
        print(f"slot count {len(slots)} vs decoded {count}")
    if reference:
        values = psnr_against(clip, reference)
        low = [i for i, v in enumerate(values) if v < 30]
        print(
            f"PSNR vs {reference}: {len(values)} frames, min {min(values):.2f} dB, "
            f"mean {sum(values) / len(values):.2f} dB; frames below 30 dB: {len(low)} {low[:10]}"
        )
        failed = failed or bool(low) or len(values) != count
    print("RESULT:", "FAIL" if failed else "OK")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
