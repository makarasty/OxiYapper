"""Cloud transcripts of the quality-reference set (R7.5), for the dev bench only.

Usage: python -I scripts/cloud-ref.py <History dir> <ids.txt> <keys.toml> <out dir> [engine ...]

This is a developer benchmark script, not part of the app. AGENTS rule 5 limits network calls
of the app to the model download, the update check and the cloud engine modules; this script is
outside the app and sends the listed recordings to the providers below only because the owner
allowed it for this benchmark (SPEC round 6, owner 2026-12-10). The app never runs it.

For each id, each engine writes `<out dir>/<id with / as _>.<engine>.txt`. A file that exists is
not sent again, so a rerun costs nothing and gives the same texts. Keys come from `keys.toml`
(`[engine] keys = ["..."]`, tried in order; a key at its quota hands over to the next). Nothing
printed holds a key or a word of a transcript, only counts and HTTP statuses. No paid feature is
switched on; an engine stops on an authentication, billing or quota error and says so.

API docs read on 2026-12-10:
- Deepgram: https://developers.deepgram.com/docs/multilingual-code-switching (POST /v1/listen,
  model=nova-3, language ru or multi, smart_format, punctuate, mip_opt_out; body is the raw wav)
- AssemblyAI: https://www.assemblyai.com/docs/pre-recorded-audio/select-the-speech-model and
  .../assemblyai-stt-3-7-migration-guide (POST /v2/upload, POST /v2/transcript with
  speech_models ["assemblyai-stt-3-7"] and language_code ru, poll GET /v2/transcript/{id})
- Gemini: https://ai.google.dev/gemini-api/docs/speech-to-text (model gemini-3.5-transcribe, POST
  v1beta/interactions, verbatim mode by default, language_codes empty so it detects). Not run on
  2026-12-10: the key was refused (HTTP 401, its service account is disabled), so the request
  shape is from the docs only.
- Groq: https://console.groq.com/docs/speech-to-text (POST /openai/v1/audio/transcriptions,
  model whisper-large-v3, temperature 0, no language so it detects)
"""

import base64
import http.client
import json
import re
import sys
import threading
import time
import tomllib
import urllib.error
import urllib.request
import uuid
from pathlib import Path

UA = "oxi-bench/1"
GEMINI_MODEL = "gemini-3.5-transcribe"
# Past this many attempts at one file the engine gives up on it (not on the engine).
RETRIES = 6
# A Retry-After longer than this is a quota that resets later, not a wait worth sitting out.
MAX_WAIT = 120


class Stop(Exception):
    """The key is refused or out of quota: nothing more is sent to this engine with it."""


class Retry(Exception):
    def __init__(self, wait: float):
        self.wait = wait


def call(req: urllib.request.Request, timeout: int = 120) -> bytes:
    """One request; raises Stop for a quota or credentials error, Retry for a rate limit."""
    req.add_header("User-Agent", UA)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.read()
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", "replace").lower()
        # A 429 is a per-minute limit unless it names the daily one: Groq's text also mentions billing.
        daily = bool(re.search(r"per day|\basd\b|daily|exhausted|insufficient", body))
        if e.code in (401, 402, 403) or (e.code == 429 and daily):
            raise Stop(f"HTTP {e.code}") from None
        if e.code == 429 or e.code >= 500:
            wait = float(e.headers.get("Retry-After") or 0)
            if wait > MAX_WAIT:
                raise Stop(f"HTTP {e.code}, retry after {wait:.0f} s") from None
            raise Retry(wait) from None
        raise RuntimeError(f"HTTP {e.code}") from None
    except (OSError, http.client.HTTPException):
        # A dropped connection, a reset or a cut body (RemoteDisconnected, IncompleteRead, timeouts).
        raise Retry(0) from None


def post_json(url: str, body: dict, headers: dict) -> dict:
    data = json.dumps(body).encode()
    req = urllib.request.Request(url, data, {**headers, "Content-Type": "application/json"})
    return json.loads(call(req))


def deepgram(language: str):
    """`ru` is the reference voter: `multi` took 2 of the first 3 short test clips for another language."""
    def run(key: str, wav: bytes) -> str:
        # mip_opt_out keeps the free tier from training on the recordings.
        url = ("https://api.deepgram.com/v1/listen?model=nova-3&smart_format=true&punctuate=true"
               f"&mip_opt_out=true&language={language}")
        req = urllib.request.Request(url, wav, {"Authorization": f"Token {key}", "Content-Type": "audio/wav"})
        r = json.loads(call(req))
        return r["results"]["channels"][0]["alternatives"][0]["transcript"]
    return run


def assemblyai(key: str, wav: bytes) -> str:
    base, h = "https://api.assemblyai.com/v2", {"authorization": key}
    up = urllib.request.Request(base + "/upload", wav, {**h, "Content-Type": "application/octet-stream"})
    audio_url = json.loads(call(up))["upload_url"]
    # Whisper-family engines drop fillers; keeping them here would score as insertions.
    job = post_json(base + "/transcript", {
        "audio_url": audio_url,
        "speech_models": ["assemblyai-stt-3-7"],
        # Detection called a 4 s Russian clip English in the first test; 3.7 keeps English terms in ru.
        "language_code": "ru",
        "disfluencies": False,
    }, h)
    for _ in range(120):
        r = json.loads(call(urllib.request.Request(f"{base}/transcript/{job['id']}", headers=h)))
        if r["status"] == "completed":
            return r["text"] or ""
        if r["status"] == "error":
            raise RuntimeError("transcription error")
        time.sleep(2)
    raise RuntimeError("timeout")


def gemini(key: str, wav: bytes) -> str:
    """Interactions API of the transcription model, verbatim mode, language detected, no vocabulary."""
    r = post_json("https://generativelanguage.googleapis.com/v1beta/interactions", {
        "model": f"models/{GEMINI_MODEL}",
        "input": [{"type": "audio", "data": base64.b64encode(wav).decode(), "mime_type": "audio/wav"}],
        "generation_config": {"transcription_config": {"language_codes": []}},
    }, {"x-goog-api-key": key})
    texts = [c["text"] for step in r["steps"] for c in step.get("content", []) if c.get("type") == "text"]
    return "".join(texts).strip()


def groq(key: str, wav: bytes) -> str:
    boundary = uuid.uuid4().hex
    fields = {"model": "whisper-large-v3", "temperature": "0", "response_format": "json"}
    body = b"".join(
        f'--{boundary}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode()
        for k, v in fields.items()
    )
    body += (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="a.wav"\r\n'
             "Content-Type: audio/wav\r\n\r\n").encode() + wav + f"\r\n--{boundary}--\r\n".encode()
    req = urllib.request.Request(
        "https://api.groq.com/openai/v1/audio/transcriptions", body,
        {"Authorization": f"Bearer {key}", "Content-Type": f"multipart/form-data; boundary={boundary}"})
    return json.loads(call(req))["text"].strip()


# Engine name -> (section of keys.toml, function).
ENGINES = {
    "deepgram": ("deepgram", deepgram("ru")),
    "deepgram-multi": ("deepgram", deepgram("multi")),
    "assemblyai": ("assemblyai", assemblyai),
    "gemini": ("gemini", gemini),
    "groq": ("groq", groq),
}


def run_engine(name: str, keys: list[str], ids: list[str], history: Path, out: Path, log: list[str]) -> None:
    fn, sent, cached, failed = ENGINES[name][1], 0, 0, 0
    keys = [k for k in keys if k]
    ki = 0
    stopped = "no key" if not keys else ""
    try:
        for rid in ids:
            dest = out / f"{rid.replace('/', '_')}.{name}.txt"
            if dest.exists():
                cached += 1
                continue
            if stopped:
                break
            wav = (history / f"{rid}.wav").read_bytes()
            last, attempt = "", 0
            while attempt < RETRIES:
                try:
                    text = fn(keys[ki], wav)
                    dest.write_text(text, "utf-8", newline="")
                    sent += 1
                    break
                except Stop as e:
                    ki += 1
                    if ki >= len(keys):
                        stopped = str(e)
                        break
                    continue  # the next key starts with all its attempts
                except Retry as e:
                    time.sleep(max(e.wait, 2 ** attempt))
                except (RuntimeError, OSError, http.client.HTTPException, KeyError, IndexError, ValueError) as e:
                    # A transient network or shape error: wait and try the same file again.
                    last = type(e).__name__ + (f" {e}" if isinstance(e, RuntimeError) else "")
                    time.sleep(2 ** attempt)
                attempt += 1
            else:
                failed += 1
                log.append(f"{name}: {rid}: gave up after {RETRIES} tries {last}".strip())
    finally:
        log.append(f"{name}: sent {sent}, cached {cached}, failed {failed}"
                   + (f", STOPPED ({stopped}) at {cached + sent + failed} of {len(ids)}" if stopped else ""))


def main(argv: list[str]) -> None:
    history, ids_file, keys_file, out = (Path(a) for a in argv[:4])
    names = argv[4:] or list(ENGINES)
    ids = [l.strip() for l in ids_file.read_text("utf-8").splitlines() if re.fullmatch(r"[\d-]+/[\d-]+", l.strip())]
    keys = tomllib.loads(keys_file.read_text("utf-8"))
    out.mkdir(parents=True, exist_ok=True)
    logs: dict[str, list[str]] = {n: [] for n in names}
    threads = [threading.Thread(target=run_engine, args=(n, keys.get(ENGINES[n][0], {}).get("keys", []), ids, history, out, logs[n]))
               for n in names]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    for n in names:
        print("\n".join(logs[n]))


if __name__ == "__main__":
    if len(sys.argv) < 5:
        sys.exit(__doc__)
    main(sys.argv[1:])
