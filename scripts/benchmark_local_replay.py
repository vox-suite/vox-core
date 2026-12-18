"""Local-only Whisper replay. No provider or network code. Report counts, never speech."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
import wave

runtime = (
    Path(__file__).resolve().parents[2] / "vox-desktop/tools/meeting-prototype/.runtime"
)
parser = argparse.ArgumentParser()
parser.add_argument("recording", type=Path)
parser.add_argument(
    "--seconds", type=int, default=7200, choices=range(1, 7201), metavar="SECONDS"
)
args = parser.parse_args()

with tempfile.TemporaryDirectory() as directory:
    base = Path(directory)
    sources = [args.recording / name for name in ("mic.wav", "system.wav")]
    durations = []
    for path in sources:
        with wave.open(str(path), "rb") as wav:
            assert wav.getparams()[:3] == (1, 2, 16000)
            with wave.open(str(base / path.name), "wb") as dest:
                dest.setparams(wav.getparams())
                dest.writeframes(wav.readframes(16000 * args.seconds))
                durations.append(dest.getnframes() / 16000)
    sources = [base / path.name for path in sources]
    print("seconds", durations, flush=True)
    mixed = base / "mixed.wav"

    def run(*command):
        subprocess.run(
            command, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )

    run(
        "ffmpeg",
        "-i",
        sources[0],
        "-i",
        sources[1],
        "-filter_complex",
        "amix=inputs=2:duration=longest",
        mixed,
    )
    for mode in ("mixed", "separate", "adaptive", "30s"):
        start = time.monotonic()
        calls = words = turns = 0
        for path in [mixed] if mode == "mixed" else sources:
            with wave.open(str(path), "rb") as wav:
                while wav.tell() < wav.getnframes():
                    seconds = (
                        30
                        if mode == "30s" or (mode == "adaptive" and not wav.tell())
                        else 300
                        if mode == "adaptive"
                        else 7200
                    )
                    samples = wav.readframes(16000 * seconds)
                    if not samples.strip(b"\0"):
                        continue
                    with wave.open(str(base / "clip.wav"), "wb") as clip:
                        clip.setparams(wav.getparams())
                        clip.writeframes(samples)
                    run(
                        runtime / "build-metal/bin/whisper-cli",
                        "-m",
                        runtime / "ggml-base.bin",
                        "-f",
                        base / "clip.wav",
                        "-l",
                        "auto",
                        "-oj",
                        "-of",
                        base / "out",
                    )
                    calls += 1
                    items = json.loads((base / "out.json").read_text())["transcription"]
                    turns += len(items)
                    words += sum(len(item["text"].split()) for item in items)
        print(
            mode,
            dict(
                calls=calls,
                seconds=round(time.monotonic() - start, 2),
                words=words,
                segments=turns,
            ),
            flush=True,
        )
