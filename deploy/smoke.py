import argparse
import base64
import hashlib
import hmac
import json
import os
import uuid
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlencode, urlparse
from urllib.request import Request, urlopen


def request(url, expected=200, *, data=None, headers=None, method=None):
    try:
        with urlopen(
            Request(url, data=data, headers=headers or {}, method=method), timeout=10
        ) as response:
            assert response.status == expected, (url, response.status)
            return response.read()
    except HTTPError as error:
        assert error.code == expected, (url, error.code)
        return error.read()


def verify(core, bridge, test_fixtures):
    request(f"{core}/health/ready")
    request(f"{bridge}/health/ready")
    accounts_api = f"{core}/v1/connector-accounts"
    request(accounts_api, 401)
    webhook = f"{bridge}/twilio/voice"
    fields = {"AccountSid": "AC" + uuid.uuid4().hex, "CallSid": "CA" + uuid.uuid4().hex}
    form = urlencode(fields).encode()
    headers = {"Content-Type": "application/x-www-form-urlencoded"}
    request(webhook, 401, data=form, headers=headers)
    request(webhook, 403, data=form, headers={**headers, "X-Twilio-Signature": "invalid"})

    if test_fixtures:
        request(accounts_api, 401, headers={"Authorization": "Bearer invalid"})
        request(accounts_api, 401, headers={"Authorization": "Bearer anonymous"})
        user = {"Authorization": "Bearer fixture-user"}
        other_user = {"Authorization": "Bearer other-fixture-user"}
        sheets = f"{accounts_api}/blueprints"
        request(sheets, 401)
        doc = {
            "drawing": {"title": "Practice", "steps": [
                {"id": "s1", "label": "Diagram", "x": 0, "y": 0,
                 "sketch": [[[1, 2], [9, 8]]], "scene": [["circle", 100, 90, 22]]}
            ], "links": []},
            "answers": [],
            "messages": [{"from": "user" if i % 2 == 0 else "vox", "text": f"Line {i}"} for i in range(102)],
        }
        position = {"selected": "s1", "index": 0, "offset": 31.5}

        def save_sheet(expected=200, **fields):
            return request(sheets, expected, data=json.dumps({
                "operation_id": str(uuid.uuid4()), "revision": 0,
                "document": dict(doc, resume=position), **fields
            }).encode(), headers={**user, "Content-Type": "application/json"})

        saved = json.loads(save_sheet())
        path = sheets + "/" + saved["id"]
        assert json.loads(request(sheets, headers=user))["sheets"][0]["id"] == saved["id"]
        assert json.loads(request(sheets, headers=other_user))["sheets"] == []
        request(path, 404, headers=other_user)
        restored = json.loads(request(path, headers=user))
        assert restored["document"] == doc and restored["resume"] == position
        doc["messages"].append({"from": "user", "text": "Continue on this phone"})
        updated = json.loads(save_sheet(**saved))
        assert updated["revision"] > saved["revision"]
        doc["messages"].append({"from": "user", "text": "Stale edit"})
        save_sheet(409, **saved)
        assert json.loads(request(path, headers=user))["document"]["messages"][-1]["text"] == "Continue on this phone"
        request(f"{path}?revision={saved['revision']}", 409, method="DELETE", headers=user)
        remove = f"{path}?revision={updated['revision']}"
        request(remove, 404, method="DELETE", headers=other_user)
        assert json.loads(request(sheets, headers=user))["sheets"][0]["revision"] == updated["revision"]
        assert json.loads(request(remove, method="DELETE", headers=user))["deleted"] == saved["id"]
        request(path, 404, headers=user)
        save_sheet(404, **updated)
        assert json.loads(request(sheets, headers=user))["sheets"] == []
        desktop = f"{core}/v1/me/desktop-voice/sessions"
        redeem = f"{core}/internal/voice/desktop"
        request(desktop, 401, method="POST")
        request(desktop, 403, headers=other_user, method="POST")
        issued = json.loads(request(desktop, headers=user, method="POST"))
        assert issued["media_path"] == "/twilio/media?transport=desktop"
        claim = json.dumps({"ticket": issued["ticket"]}).encode()
        request(redeem, 401, headers={"Content-Type": "application/json"}, data=claim)
        service = {"Authorization": f"Bearer {os.environ['VOX_VOICE_SERVICE_TOKEN']}", "Content-Type": "application/json"}
        connected = json.loads(request(redeem, headers=service, data=claim))
        assert connected["session_id"] == issued["session_id"]
        assert connected["identity"]["name"] == "Vox"
        assert connected["identity"]["voice"] == "aai-montgomery"
        request(redeem, 401, headers=service, data=claim)
        accounts = json.loads(request(accounts_api, headers=user))
        assert accounts == {
            "accounts": [],
            "providers": {
                "spotify": True, "playstation": True, "google_calendar": True,
                "gmail": True, "devrev": True, "github": True, "steam": True,
                "youtube": True, "fold": True,
            },
        }
        request(f"{accounts_api}/fold/status", 401)
        assert json.loads(request(f"{accounts_api}/fold/status", headers=user)) == {"connected": False}
        setup = json.loads(request(f"{accounts_api}/spotify/start", headers=user, method="POST"))
        authorize = urlparse(setup["url"])
        assert authorize.netloc == "accounts.spotify.com"
        authorization = parse_qs(authorize.query)
        assert authorization["code_challenge_method"] == ["S256"]
        redirect = urlparse(authorization["redirect_uri"][0])
        assert redirect.path == "/v1/connectors/spotify/callback"
        callback = request(f"{core}{redirect.path}?state=unknown", 400)
        assert b"Spotify setup could not be completed" in callback
        setup_api = f"{accounts_api}/spotify/setup/{uuid.UUID(setup['id'])}"
        assert json.loads(request(setup_api, headers=user))["status"] == "pending"
        request(setup_api, 404, headers=other_user)
        request(setup_api, 204, headers=user, method="DELETE")
        assert json.loads(request(setup_api, headers=user))["status"] == "cancelled"
        for provider, scope in (
            ("google_calendar", "https://www.googleapis.com/auth/calendar.events.readonly"),
            ("gmail", "https://www.googleapis.com/auth/gmail.metadata"),
        ):
            setup = json.loads(request(f"{accounts_api}/{provider}/start", headers=user, method="POST"))
            authorize = urlparse(setup["url"])
            params = parse_qs(authorize.query)
            assert authorize.netloc == "accounts.google.com"
            assert scope in params["scope"][0].split()
            assert params["code_challenge_method"] == ["S256"]
            status_url = f"{accounts_api}/{provider}/setup/{uuid.UUID(setup['id'])}"
            request(status_url, 404, headers=other_user)
            request(f"{accounts_api}/spotify/setup/{setup['id']}", 404, headers=user)
            request(f"{core}/v1/connectors/spotify/callback?{urlencode({'state': params['state'][0]})}", 400)
            assert json.loads(request(status_url, headers=user))["status"] == "pending"
            request(f"{core}/v1/connectors/google/callback?{urlencode({'state': params['state'][0]})}", 400)
            assert json.loads(request(status_url, headers=user))["status"] == "failed"

        setup = json.loads(request(f"{accounts_api}/steam/start", headers=user, method="POST"))
        authorize = urlparse(setup["url"])
        params = parse_qs(authorize.query)
        assert (authorize.netloc, authorize.path) == ("steamcommunity.com", "/openid/login")
        assert params["openid.mode"] == ["checkid_setup"]
        callback = urlparse(params["openid.return_to"][0])
        assert callback.path == "/v1/connectors/steam/callback"
        steam_status = f"{accounts_api}/steam/setup/{uuid.UUID(setup['id'])}"
        request(steam_status, 404, headers=other_user)
        assert json.loads(request(steam_status, headers=user))["status"] == "pending"
        failure = request(f"{core}{callback.path}?{callback.query}&openid.mode=cancel", 400)
        assert b"Steam setup could not be completed" in failure
        assert json.loads(request(steam_status, headers=user))["status"] == "failed"

        request(f"{accounts_api}/github/link", 401, headers={"Content-Type": "application/json"},
                data=b'{"pat":"fixture"}', method="POST")
        request(f"{accounts_api}/devrev/link", 401, headers={"Content-Type": "application/json"},
                data=b'{"pat":"fixture"}', method="POST")
        request(f"{accounts_api}/{uuid.uuid4()}/sync", 404, headers=user, method="POST")

        signed = "https://voice.example.test/twilio/voice"
        signed += "".join(key + value for key, value in sorted(fields.items()))
        signature = hmac.new(os.environ["TWILIO_AUTH_TOKEN"].encode(), signed.encode(), hashlib.sha1)
        headers["X-Twilio-Signature"] = base64.b64encode(signature.digest()).decode()
        request(webhook, 403, data=form, headers=headers)

    print("Core authorization and Bridge webhook smoke checks passed.")


class AuthFixture(BaseHTTPRequestHandler):
    def do_GET(self):
        auth = self.headers.get("Authorization")
        if self.path != "/auth/v1/user" or self.headers.get("apikey") != "fixture-anon":
            self.send_error(404)
        elif auth not in ("Bearer fixture-user", "Bearer other-fixture-user", "Bearer anonymous"):
            self.send_error(401)
        else:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({
                "id": "9bbb5984-ff1c-4514-9b58-88d75f67596e"
                if auth == "Bearer other-fixture-user"
                else "74b24a45-826f-4aee-99dc-af1180835363",
                "is_anonymous": auth == "Bearer anonymous",
                "phone": "15555550110" if auth == "Bearer fixture-user" else None,
                "phone_confirmed_at": "2026-11-01T00:00:00Z" if auth == "Bearer fixture-user" else None,
            }).encode())


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--serve-auth-fixture", action="store_true")
    parser.add_argument("--test-fixtures", action="store_true")
    parser.add_argument("--core", default="http://127.0.0.1:8787")
    parser.add_argument("--bridge", default="http://127.0.0.1:8080")
    args = parser.parse_args()
    if args.serve_auth_fixture:
        HTTPServer(("0.0.0.0", 9000), AuthFixture).serve_forever()
    else:
        verify(args.core, args.bridge, args.test_fixtures)
