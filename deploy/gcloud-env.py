"""Render Compose configuration from the Vox Secret Manager project."""

import json
import os
from pathlib import Path
import subprocess
import sys
from urllib.parse import parse_qsl, quote, urlencode, urlsplit, urlunsplit


def secret(name):
    result = subprocess.run(
        [
            "gcloud", "secrets", "versions", "access", "latest",
            "--project=vox-agent-507800", f"--secret={name}",
        ],
        capture_output=True,
        text=True,
    )
    if result.returncode or not result.stdout.strip():
        raise SystemExit(f"Cannot read Google Secret Manager secret {name}")
    return result.stdout.strip()


def write_env(target, values):
    with target.open("x") as output:
        for key, value in values.items():
            if not isinstance(value, str) or any(char in value for char in "\r\n\0"):
                raise SystemExit(f"Invalid single-line configuration value for {key}")
            escaped = value.replace("'", "\\'")
            output.write(f"{key}='{escaped}'\n")


def main(destination):
    os.umask(0o077)
    destination.mkdir(parents=True, exist_ok=True)
    auth_url = os.environ["VOX_SUPABASE_URL"]
    auth = urlsplit(auth_url)
    if auth.scheme != "https" or not auth.hostname or not auth.hostname.endswith(".supabase.co"):
        raise SystemExit("VOX_SUPABASE_URL must use the linked project's HTTPS origin")
    project_ref = auth.hostname.split(".")[0]
    admin = urlsplit(secret("DATABASE_URL"))
    if (not admin.hostname or not admin.hostname.endswith(".pooler.supabase.com")
        or admin.username != f"postgres.{project_ref}" or admin.port not in (None, 5432)):
        raise SystemExit("DATABASE_URL must be the linked Supabase project's session pooler")

    keys = json.loads(secret("VOX_ORACLE_DATABASE_SECRETS"))
    ca = "/bundle/supabase-ca.crt"
    params = dict(parse_qsl(admin.query))
    params.update(sslmode="verify-full", sslrootcert=ca)
    admin_url = urlunsplit(admin._replace(query=urlencode(params)))

    def runtime_url(role, password, query):
        netloc = f"{role}.{project_ref}:{quote(password, safe='')}@{admin.hostname}:5432"
        return urlunsplit(admin._replace(netloc=netloc, query=urlencode(query)))

    provider = {}
    if public := os.environ.get("VOX_KRAM_PUBLIC_KEY"):
        provider["VOX_KRAM_PUBLIC_KEY"] = public
    if model := os.environ.get("VOX_AGENT_MODEL"):
        credential = "GEMINI_API_KEY" if model.startswith("gemini-") else "OPENAI_API_KEY"
        provider.update(VOX_AGENT_MODEL=model, VOX_VOICE_MODEL=os.environ.get("VOX_VOICE_MODEL", "default"))
        provider[credential] = secret(credential)
    if meetings_key_secret := os.environ.get("VOX_MEETINGS_GEMINI_KEY_SECRET"):
        provider["VOX_MEETINGS_GEMINI_API_KEY"] = secret(meetings_key_secret)
    if redirect := os.environ.get("FOLD_REDIRECT_URI"):
        provider.update(FOLD_REDIRECT_URI=redirect)
    if redirect := os.environ.get("SPOTIFY_REDIRECT_URI"):
        provider.update(SPOTIFY_CLIENT_ID=secret("SPOTIFY_CLIENT_ID"), SPOTIFY_REDIRECT_URI=redirect)
    if redirect := os.environ.get("PSN_REDIRECT_URI"):
        provider.update(
            PSN_CLIENT_ID=secret("PSN_CLIENT_ID"),
            PSN_CLIENT_SECRET=secret("PSN_CLIENT_SECRET"),
            PSN_REDIRECT_URI=redirect,
        )
    if redirect := os.environ.get("GOOGLE_CONNECTOR_REDIRECT_URI"):
        provider.update(
            GOOGLE_CLIENT_ID=secret("GOOGLE_OAUTH_CLIENT_ID"),
            GOOGLE_CLIENT_SECRET=secret("GOOGLE_CLIENT_SECRET"),
            GOOGLE_CONNECTOR_REDIRECT_URI=redirect,
        )
    if redirect := os.environ.get("STEAM_CONNECTOR_REDIRECT_URI"):
        provider.update(
            STEAM_WEB_API_KEY=secret("STEAM_WEB_API_KEY"),
            STEAM_CONNECTOR_REDIRECT_URI=redirect,
        )
    for flag in ("VOX_GMAIL_ENABLED", "VOX_DEVREV_ENABLED"):
        if os.environ.get(flag) == "true":
            provider[flag] = "true"
    write_env(destination / "stack.env", {
        "VOX_STORAGE_ADMIN_URL": admin_url,
        "VOX_STORAGE_RUNTIME_URL": runtime_url("vox_runtime", keys["VOX_RUNTIME_PASSWORD"], params),
        "VOX_BRIDGE_DATABASE_URL": runtime_url("vox_voice", keys["VOX_BRIDGE_PASSWORD"], {"sslmode": "require"}),
        "VOX_POSTGRES_CA_FILE": ca,
        "VOX_RUNTIME_PASSWORD": keys["VOX_RUNTIME_PASSWORD"],
        "VOX_BRIDGE_PASSWORD": keys["VOX_BRIDGE_PASSWORD"],
        "VOX_CONNECTOR_KEY": keys["VOX_CONNECTOR_KEY"],
        "VOX_SUPABASE_URL": auth_url,
        "VOX_SUPABASE_ANON_KEY": os.environ["VOX_SUPABASE_ANON_KEY"],
        "VOX_VOICE_SERVICE_TOKEN": secret("VOX_VOICE_SERVICE_TOKEN"),
        "VOX_BRIDGE_HOST": os.environ["VOX_BRIDGE_HOST"],
        "TWILIO_AUTH_TOKEN": secret("TWILIO_AUTH_TOKEN"),
        "JEV_API_KEY": secret("JEV_API_KEY"),
        "ASSEMBLY_AI_API_KEY": secret("ASSEMBLYAI_API_KEY"),
    })
    write_env(destination / "core.env", provider)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
