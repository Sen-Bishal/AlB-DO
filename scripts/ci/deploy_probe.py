#!/usr/bin/env python3
"""Drive a deployed ALBEDO app over HTTP, the way a browser would.

    deploy_probe.py wait  BASE            # /_albedo/health answers 200 within 90 s
    deploy_probe.py write BASE MARKER     # sign the scaffold's guestbook, see the row
    deploy_probe.py read  BASE MARKER     # the row is still on the page

Standard library only: CI runners and a clean box have python3 and nothing else
we can count on. Exit status is the verdict; every failure says what it saw.
"""

import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Client:
    """Keeps cookies by hand. The tab cookie is `__Host-…; Secure`, and
    http.cookiejar never returns a Secure cookie over plain HTTP; a browser
    does on localhost, which it treats as a secure context."""

    def __init__(self):
        self.opener = urllib.request.build_opener(NoRedirect())
        self.cookies = {}

    def open(self, request):
        if not isinstance(request, urllib.request.Request):
            request = urllib.request.Request(request)
        if self.cookies:
            request.add_header(
                "Cookie", "; ".join(f"{k}={v}" for k, v in self.cookies.items())
            )
        try:
            response = self.opener.open(request, timeout=10)
        except urllib.error.HTTPError as error:
            response = error
        for header in response.headers.get_all("Set-Cookie") or []:
            name, _, value = header.split(";", 1)[0].partition("=")
            self.cookies[name.strip()] = value.strip()
        status = getattr(response, "status", None) or response.code
        return status, response.read().decode("utf-8", "replace")


def client():
    return Client()


def get(opener, url):
    return opener.open(url)


def fail(message):
    print(f"deploy probe: FAIL: {message}", file=sys.stderr)
    sys.exit(1)


def wait(base):
    deadline = time.time() + 90
    last = None
    while time.time() < deadline:
        try:
            status, _ = get(client(), f"{base}/_albedo/health")
            if status == 200:
                print(f"deploy probe: {base} is up")
                return
            last = status
        except OSError as error:
            last = error
        time.sleep(1)
    fail(f"{base}/_albedo/health never answered 200 (last: {last})")


def hidden_fields(html):
    fields = []
    for tag in re.findall(r"<input[^>]*>", html):
        if 'type="hidden"' not in tag:
            continue
        name = re.search(r'name="([^"]*)"', tag)
        value = re.search(r'value="([^"]*)"', tag)
        if name and value and name.group(1) not in dict(fields):
            fields.append((name.group(1), value.group(1)))
    return fields


def write(base, marker):
    opener = client()
    status, html = get(opener, f"{base}/guestbook")
    if status != 200:
        fail(f"GET /guestbook answered {status}")
    fields = hidden_fields(html)
    if "_csrf" not in dict(fields):
        fail("the guestbook form carries no _csrf field")
    fields += [("author", "deploy-probe"), ("message", marker)]
    request = urllib.request.Request(
        f"{base}/_albedo/action/sign_guestbook",
        data=urllib.parse.urlencode(fields).encode(),
        headers={"Origin": base},
        method="POST",
    )
    status, body = opener.open(request)
    if status not in (200, 303):
        fail(f"POST sign_guestbook answered {status}: {body[:500]}")
    read(base, marker)


def read(base, marker):
    deadline = time.time() + 15
    while time.time() < deadline:
        status, html = get(client(), f"{base}/guestbook")
        if status == 200 and marker in html:
            print(f"deploy probe: {base} shows {marker}")
            return
        time.sleep(0.5)
    fail(f"{base}/guestbook does not show {marker} (last status {status})")


def main():
    if len(sys.argv) < 3:
        fail(__doc__)
    mode, base = sys.argv[1], sys.argv[2].rstrip("/")
    if mode == "wait":
        wait(base)
    elif mode in ("write", "read") and len(sys.argv) == 4:
        (write if mode == "write" else read)(base, sys.argv[3])
    else:
        fail(__doc__)


if __name__ == "__main__":
    main()
