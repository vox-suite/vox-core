"""Replay a complete, synthetic, two-lane meeting. Never reads the user's recordings."""

import argparse, base64, json, os, re, subprocess, tempfile, time, wave
from pathlib import Path
from array import array

RUNTIME = (
    Path(__file__).resolve().parents[2] / "vox-desktop/tools/meeting-prototype/.runtime"
)
SCRIPT = [
    "Thanks for joining. We need to decide whether the customer portal can ship this Friday.",
    "I checked the logs this morning. Three customers saw broken images after signing in.",
    "Are those the ones from the migration, or did we see this before the change?",
    "We saw it before. The signed link expires after an hour, but the page stays cached all day.",
    "Can we refresh the page five minutes before the first link expires?",
    "Yes. I can prepare the change tomorrow and ask the infrastructure team to review it.",
    "Wait a second. That could cause too many requests during peak traffic.",
    "Good point. Let's measure the request rate first. Do not deploy until we have those numbers.",
    "I can run the performance test on Wednesday. I will share the results in the project channel.",
    "Can you include a sample with fifty images and another one with two hundred?",
    "Yes, and I will repeat the test with a cold cache. What about the mobile application?",
    "The mobile application is out of scope. Let's keep this change limited to the web portal.",
    "Okay. To confirm, the performance test happens on Wednesday and the release is still pending.",
    "Correct. We will make the final decision after the review. Thanks everyone.",
]


def run(*cmd):
    subprocess.run(
        cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )


def save(path, samples):
    with wave.open(str(path), "wb") as out:
        out.setparams((1, 2, 16000, 0, "NONE", "NONE"))
        out.writeframes(samples.tobytes())


def fixture():
    lanes = [array("h"), array("h")]
    starts = []
    for i, line in enumerate(SCRIPT):
        run(
            "say",
            "-v",
            ["Samantha", "Daniel", "Karen"][i % 3],
            "-r",
            "148",
            "-o",
            "clip.aiff",
            line,
        )
        run(
            "ffmpeg",
            "-loglevel",
            "error",
            "-y",
            "-i",
            "clip.aiff",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-f",
            "s16le",
            "clip.raw",
        )
        speech = array("h", Path("clip.raw").read_bytes())
        start = max(map(len, lanes)) + (-12800 if i % 14 in (6, 9) else 5600)
        starts.extend([start // 16] * len(words(line)))
        lane = lanes[int(i % 3 != 0)]
        lane.extend(array("h", [0]) * (start - len(lane)))
        lane.extend(speech)
    size = max(map(len, lanes)) + 16000
    for lane in lanes:
        lane.extend(array("h", [0]) * (size - len(lane)))
    return starts, *lanes, array("h", ((x + y) // 2 for x, y in zip(*lanes)))


def words(s):
    return re.findall("[a-z0-9]+", s.lower().replace("'", "").replace("’", ""))


def errors(turns, starts):
    from difflib import SequenceMatcher

    hyp = " ".join(s for t, s in turns)
    ref = words(" ".join(SCRIPT))
    h = words(hyp)
    d = list(range(len(h) + 1))
    for i, a in enumerate(ref):
        row = [i + 1]
        for j, b in enumerate(h):
            row.append(min(row[-1] + 1, d[j + 1] + 1, d[j] + (a != b)))
        d = row
    from collections import Counter

    times = [t for t, s in turns for _ in words(s)]
    # Compare first words of scripted lines, using only aligned reference words.
    offsets = sorted(
        abs(times[b + i] - starts[a + i])
        for a, b, n in SequenceMatcher(
            None, ref, h, autojunk=False
        ).get_matching_blocks()
        for i in range(n)
        if a + i == 0 or starts[a + i] != starts[a + i - 1]
    )
    return dict(
        matched_starts=len(offsets),
        median_ms=offsets[len(offsets) // 2] if offsets else None,
        missing=sum((Counter(ref) - Counter(h)).values()),
        reference=len(ref),
        words=len(h),
        wer=round(d[-1] / len(ref), 4),
    )


def request(endpoint, payload):
    Path("request.json").write_text(json.dumps(payload))
    response = subprocess.run(
        [
            "curl",
            "-sS",
            "--max-time",
            "120",
            "-H",
            "@-",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@request.json",
            "https://generativelanguage.googleapis.com/v1beta/" + endpoint,
        ],
        input=("x-goog-api-key: " + os.environ["GEMINI_API_KEY"] + "\n").encode(),
        stdout=subprocess.PIPE,
        check=True,
    )
    data = json.loads(response.stdout)
    if "error" in data:
        raise ValueError(data["error"].get("status"))
    return data


def infer(engine, clips):
    parts = []
    for lane, pcm in clips:
        save("audio.wav", pcm)
        if engine == "whisper":
            run(
                RUNTIME / "build-metal/bin/whisper-cli",
                "-m",
                RUNTIME / "ggml-base.bin",
                "-f",
                "audio.wav",
                "-oj",
                "-of",
                "out",
                "-l",
                "en",
            )
            return [
                (s["offsets"]["from"], s["text"])
                for s in json.loads(Path("out.json").read_text())["transcription"]
            ]
        data = base64.b64encode(Path("audio.wav").read_bytes()).decode()
        parts.extend(
            [{"text": lane}, {"inlineData": {"mimeType": "audio/wav", "data": data}}]
        )
    if engine == "transcribe":
        r = request(
            "interactions",
            dict(
                model="gemini-transcribe-1",
                store=False,
                input=[dict(type="audio", data=data, mime_type="audio/wav")],
                generation_config=dict(
                    transcription_config=dict(
                        mode=dict(
                            type="verbatim",
                            diarization_mode="speaker",
                            timestamp_granularities=["word"],
                        )
                    )
                ),
            ),
        )
        items = r.get("outputs", r.get("steps", []))
        return [
            (round(float(word["start_offset"].removesuffix("s")) * 1000), word["text"])
            for block in items
            for t in block.get("content", [block])
            for word in t.get("annotations", [])
            if word["type"] == "word_info"
        ]
    prompt = "Transcribe only audible speech. Return [] for silence. Preserve spoken English, technical terms, names and numbers. Short chronological utterances with start_ms, end_ms and text. No speaker labels. All tracks start at zero and run concurrently. Merge in chronological order."
    if len(clips) == 1:
        # Match the prompt and bounds used in Core for the single-track runs.
        source = (
            Path(__file__).resolve().parents[1] / "src/meetings/transcription/gemini.rs"
        ).read_text()
        prompt = source.split('format!("Transcribe only audible speech.', 1)[1].split(
            '")', 1
        )[0]
        length = (len(pcm) + 15) // 16
        prompt = "Transcribe only audible speech." + prompt.replace(
            "{length}", str(length)
        )
        parts = parts[1:]
    schema = dict(
        type="array",
        items=dict(
            type="object",
            properties=dict(
                start_ms=dict(type="integer"),
                end_ms=dict(type="integer"),
                text=dict(type="string"),
            ),
            required=["start_ms", "end_ms", "text"],
        ),
    )
    if len(clips) == 1:
        for field in ("start_ms", "end_ms"):
            schema["items"]["properties"][field].update(
                minimum=int(field == "end_ms"), maximum=length
            )
    r = request(
        "models/gemini-3.1-flash-lite:generateContent",
        dict(
            systemInstruction=dict(parts=[dict(text=prompt)]),
            contents=[dict(parts=parts)],
            generationConfig=dict(
                temperature=0,
                responseMimeType="application/json",
                responseJsonSchema=schema,
            ),
        ),
    )
    c = r["candidates"][0]
    if c["finishReason"] != "STOP":
        raise ValueError(c["finishReason"])
    return [
        (s["start_ms"], s["text"])
        for s in json.loads(c["content"]["parts"][-1]["text"])
    ]


def main():
    global SCRIPT
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--strategy",
        choices=["mixed", "separate", "dual", "windows", "30s", "adaptive", "bounded"],
    )
    parser.add_argument("--long", action="store_true")
    parser.add_argument("--cloud", action="store_true")
    parser.add_argument("--timed", action="store_true")
    args = parser.parse_args()
    if args.long:
        SCRIPT = [
            s.replace("customer portal", project)
            .replace("Friday", day)
            .replace("Wednesday", test)
            .replace("images", item)
            .replace("project channel", channel)
            for project, day, test, item, channel in [
                ("customer portal", "Friday", "Wednesday", "images", "project channel"),
                (
                    "employee dashboard",
                    "Monday",
                    "Thursday",
                    "charts",
                    "engineering channel",
                ),
                ("support center", "Tuesday", "Monday", "documents", "support channel"),
                (
                    "developer console",
                    "Thursday",
                    "Tuesday",
                    "screenshots",
                    "release channel",
                ),
            ]
            for s in SCRIPT
        ]
    starts, mic, system, mix = fixture()
    print("seconds", len(mix) / 16000, flush=True)
    for engine in (
        ["transcribe"]
        if args.timed
        else ["flash", "transcribe"]
        if args.cloud
        else ["whisper"]
    ):
        for mode in (
            [args.strategy]
            if args.strategy
            else ["adaptive", "bounded", "windows", "separate", "mixed", "30s", "dual"]
        ):
            if (mode == "dual" and engine != "flash") or (
                engine == "transcribe" and mode not in ("mixed", "adaptive", "separate")
            ):
                continue
            start = time.monotonic()
            turns = []
            calls = 0
            try:
                step = {"30s": 480000, "windows": 1440000, "bounded": 1440000}.get(
                    mode, len(mix)
                )
                offset = 0
                while offset < len(mix):
                    if mode == "adaptive":
                        step = 480000 if offset == 0 else 4800000
                    lanes = [
                        ("mic", mic[offset : offset + step]),
                        ("remote", system[offset : offset + step]),
                    ]
                    batches = (
                        [lanes]
                        if mode == "dual"
                        else [[("mix", mix)]]
                        if mode == "mixed"
                        else [[("mix", mix[offset : offset + step])]]
                        if mode == "windows"
                        else [[l] for l in lanes]
                    )
                    for batch in batches:
                        if not any(batch[0][1]) and len(batch) == 1:
                            continue
                        calls += 1
                        turns.extend(
                            (t + offset // 16, s) for t, s in infer(engine, batch)
                        )
                    offset += step
                print(
                    engine,
                    mode,
                    calls,
                    round(time.monotonic() - start, 2),
                    errors(sorted(turns, key=lambda x: x[0]), starts),
                    flush=True,
                )

            except Exception as e:
                print(engine, mode, type(e).__name__, str(e)[:100], flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        os.chdir(tmp)
        main()
