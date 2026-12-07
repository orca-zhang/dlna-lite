"""Exercise SQLite, UPnP, playback, auth, observers, and both engines over real sockets."""

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import contextlib
import http.client
import http.server
import os
from pathlib import Path
from queue import Empty, Queue
import re
import signal
import socket
import sqlite3
import subprocess
import tempfile
from threading import Thread
import time
import xml.etree.ElementTree as XML


GROUP = "239.255.255.250"
SERVICE = "urn:schemas-upnp-org:service:"
ADMIN_TOKEN = "smoke-admin-token-for-local-tests-only"
BASIC = "Basic " + base64.b64encode(b"player:test-password").decode()
SAMPLE = bytes(range(80))


class Callback(http.server.BaseHTTPRequestHandler):
    def do_NOTIFY(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.notifications.put((self.headers, XML.fromstring(body)))
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *_):
        pass


def request(addr, method, path, headers=None, body=None):
    connection = http.client.HTTPConnection(*addr, timeout=6)
    try:
        connection.request(method, path, body=body, headers=headers or {})
        response = connection.getresponse()
        return response.status, response.headers, response.read()
    finally:
        connection.close()


def soap(addr, action, args="", headers=None, service="ContentDirectory"):
    urn = f"{SERVICE}{service}:1"
    body = f'''<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
        <u:{action} xmlns:u="{urn}">{args}</u:{action}></s:Body></s:Envelope>'''
    request_headers = {"SOAPACTION": f'"{urn}#{action}"', "Content-Type": "text/xml"}
    request_headers.update(headers or {})
    status, _, payload = request(addr, "POST", f"/upnp/control/{service}1", request_headers, body)
    assert status == 200, (action, status, payload)
    return XML.fromstring(payload)


def discovery(addr, udn):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_UDP) as search:
        search.bind((addr[0], 0))
        search.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(addr[0]))
        search.settimeout(3)
        query = f'M-SEARCH * HTTP/1.1\r\nHOST: {GROUP}:1900\r\nMAN: "ssdp:discover"\r\nMX: 1\r\nST: ssdp:all\r\n\r\n'
        search.sendto(query.encode(), (GROUP, 1900))
        targets = set()
        while len(targets) != 5:
            message = search.recv(4096).decode()
            headers = dict(line.split(": ", 1) for line in message.splitlines()[1:] if ": " in line)
            if headers.get("LOCATION") != f"http://{addr[0]}:{addr[1]}/device.xml":
                continue
            assert message.startswith("HTTP/1.1 200 OK\r\n") and headers["USN"].startswith(udn)
            targets.add(headers["ST"])
        assert {udn, "upnp:rootdevice", "urn:schemas-upnp-org:device:MediaServer:1",
                SERVICE + "ContentDirectory:1", SERVICE + "ConnectionManager:1"} == targets


def sqlite_fixture(db, sample, private):
    with contextlib.closing(sqlite3.connect(db)) as connection, connection:
        connection.execute("""CREATE TABLE media (id INTEGER PRIMARY KEY, path TEXT UNIQUE,
                           title TEXT, mime TEXT, size INTEGER, modified_unix INTEGER)""")
        connection.executemany("INSERT INTO media VALUES (?, ?, ?, 'video/mp4', ?, 1)", [
            (7, str(sample), sample.name, sample.stat().st_size), (99, str(private), private.name, len(SAMPLE)),
        ])


def run(server_path, external, ssdp):
    if ssdp:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as route:
            route.connect((GROUP, 1900))
            ip = route.getsockname()[0]
    else:
        ip = "127.0.0.1"
    with tempfile.TemporaryDirectory(prefix="dlna-lite-smoke-") as directory, CallbackServer(ip) as callback:
        root = Path(directory)
        shared = root / "shared"
        shared.mkdir()
        sample = shared / "Song & Video.mp4"
        video = SAMPLE * 430_000  # Cross a 32 MiB sendfile batch in the pipelined Range check.
        sample.write_bytes(video)
        private = root / "private.mp4"
        private.write_bytes(SAMPLE)
        icon = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a1boAAAAASUVORK5CYII=")
        (root / "icon.png").write_bytes(icon)
        config = root / "dlna-lite.toml"
        database = root / "index.sqlite3"
        media_auth = 'media_user = "player"\nmedia_password_env = "DLNA_SMOKE_MEDIA"' if external else ""
        if external:
            sqlite_fixture(database, sample, private)
        config.write_text(f'''[server]
bind = "{ip}:0"
advertise_ip = "{ip}"
ssdp = {str(ssdp).lower()}
[device]
name = "DLNA & test"
[device.icon]
path = "icon.png"
width = 1
height = 1
depth = 8
[library]
roots = ["shared"]
refresh_seconds = 1
[database]
kind = "sqlite"
path = "index.sqlite3"
scan = {str(not external).lower()}
[auth]
admin_token_env = "DLNA_SMOKE_ADMIN"
{media_auth}
''', encoding="utf-8")
        env = dict(os.environ, DLNA_SMOKE_ADMIN=ADMIN_TOKEN, DLNA_SMOKE_MEDIA="test-password")
        headers = {"Authorization": BASIC} if external else {}
        admin = {"Authorization": "Bearer " + ADMIN_TOKEN}
        with running(server_path, config, env) as (addr, log):
            if external:
                assert request(addr, "GET", "/device.xml")[0] == 401
            status, _, device = request(addr, "GET", "/device.xml", headers)
            assert status == 200
            device = XML.fromstring(device)
            assert device.findtext(".//{*}friendlyName") == "DLNA & test"
            udn = device.findtext(".//{*}UDN")
            assert udn == "uuid:" + (root / "dlna-lite.uuid").read_text().strip()
            if ssdp:
                discovery(addr, udn)
            icon_reply = request(addr, "GET", "/icon", headers)
            assert icon_reply[0] == 200 and icon_reply[1]["Content-Type"] == "image/png" and icon_reply[2] == icon
            for scpd in ("ContentDirectory", "ConnectionManager"):
                status, _, description = request(addr, "GET", f"/{scpd}.xml", headers)
                assert status == 200 and XML.fromstring(description).find("{*}actionList") is not None
            assert request(addr, "POST", "/admin/refresh", headers)[0] == 401
            assert request(addr, "POST", "/admin/refresh", admin)[0] == 200

            children = soap(addr, "Browse", '<ObjectID>0</ObjectID><BrowseFlag>BrowseDirectChildren</BrowseFlag><RequestedCount>1</RequestedCount>', headers)
            assert children.findtext(".//TotalMatches") == "1"
            didl = XML.fromstring(children.findtext(".//Result"))
            assert didl.tag == "{urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/}DIDL-Lite"
            assert didl.findtext(".//{*}title") == sample.name
            resource = didl.findtext(".//{*}res").split("/media/", 1)[1]
            path = f"/media/{resource}"
            root_object = soap(addr, "Browse", '<ObjectID>0</ObjectID><BrowseFlag>BrowseMetadata</BrowseFlag>', headers)
            assert XML.fromstring(root_object.findtext(".//Result"))[0].attrib["parentID"] == "-1"
            assert soap(addr, "GetCurrentConnectionIDs", headers=headers, service="ConnectionManager").findtext(".//ConnectionIDs") == "0"
            assert soap(addr, "GetCurrentConnectionInfo", "<ConnectionID>0</ConnectionID>", headers, "ConnectionManager").findtext(".//Direction") == "Output"
            protocols = soap(addr, "GetProtocolInfo", headers=headers, service="ConnectionManager").findtext(".//Source")
            assert set(protocols.split(",")) >= {f"http-get:*:{mime}:*" for mime in ("video/mp4", "audio/mpeg", "image/jpeg")}
            assert request(addr, "GET", path, headers)[2] == video
            feature_headers = {**headers, "getcontentFeatures.dlna.org": "1"}
            status, response_headers, response = request(addr, "GET", path, {**feature_headers, "Range": "bytes=10-15"})
            assert status == 206 and response == video[10:16] and response_headers["Content-Range"] == f"bytes 10-15/{len(video)}"
            assert response_headers["Content-Security-Policy"] == "sandbox"
            features = response_headers["contentFeatures.dlna.org"]
            assert features.startswith("DLNA.ORG_OP=01;DLNA.ORG_CI=0;")
            assert didl.find(".//{*}res").attrib["protocolInfo"] == "http-get:*:video/mp4:" + features
            assert response_headers["transferMode.dlna.org"] == "Streaming"
            assert request(addr, "GET", path, {**headers, "Range": f"bytes={len(video)}-"})[0] == 416
            status, response_headers, response = request(addr, "HEAD", path, feature_headers)
            assert status == 200 and response_headers["Content-Length"] == str(len(video)) and not response
            assert response_headers["contentFeatures.dlna.org"] == features
            modified = response_headers["Last-Modified"]
            status, cached_headers, cached_body = request(addr, "GET", path, {**headers, "If-Modified-Since": modified})
            assert status == 304 and cached_headers["Last-Modified"] == modified and not cached_body
            assert request(addr, "HEAD", path, {**headers, "If-None-Match": "*"})[0] == 304
            assert request(addr, "GET", path, {**headers, "If-None-Match": '"other"', "If-Modified-Since": modified})[2] == video
            assert request(addr, "GET", path, {**headers, "Range": "bytes=10-15", "If-Range": modified})[2] == video[10:16]
            assert request(addr, "GET", path, {**headers, "Range": "bytes=10-15", "If-Range": "Thu, 01 Jan 1970 00:00:01 GMT"})[2] == video
            with socket.create_connection(addr, timeout=6) as peer, peer.makefile("rb") as replies:
                common = f"Host: {addr[0]}:{addr[1]}\r\n"
                common += "".join(f"{name}: {value}\r\n" for name, value in headers.items())
                peer.sendall((
                    f"GET {path} HTTP/1.1\r\n{common}Range: bytes=3-\r\n\r\n"
                    f"GET {path} HTTP/1.1\r\n{common}Range: bytes=-4\r\n\r\n"
                    f"GET /icon HTTP/1.1\r\n{common}Connection: close\r\n\r\n"
                ).encode("ascii"))
                for code, expected in ((206, video[3:]), (206, video[-4:]), (200, icon)):
                    assert replies.readline().split()[1:2] == [str(code).encode("ascii")]
                    assert int(http.client.parse_headers(replies)["Content-Length"]) == len(expected)
                    assert replies.read(len(expected)) == expected
            if not external:
                with ThreadPoolExecutor(max_workers=4) as pool:
                    downloads = [pool.submit(request, addr, "GET", path, headers) for _ in range(4)]
                    for download in downloads:
                        status, _, body = download.result()
                        assert status == 200 and body == video
            if external:
                assert request(addr, "GET", "/media/99", headers)[0] == 404
            search = soap(addr, "Search", '<ContainerID>0</ContainerID><SearchCriteria>dc:title contains "song"</SearchCriteria>', headers)
            assert search.findtext(".//TotalMatches") == "1"

            events = "/upnp/event/ContentDirectory1"
            assert request(addr, "SUBSCRIBE", events, {**headers, "NT": "upnp:event", "CALLBACK": "<http://127.0.0.2:90/>"})[0] == 412
            url = f"http://{ip}:{callback.server_port}/update"
            status, response_headers, _ = request(addr, "SUBSCRIBE", events, {**headers, "NT": "upnp:event", "CALLBACK": f"<{url}>"})
            assert status == 200
            sid = response_headers["SID"]
            notify_headers, notify = callback.notifications.get(timeout=8)
            baseline = int(notify.findtext(".//SystemUpdateID"))
            assert notify_headers["SID"] == sid and notify_headers["SEQ"] == "0"
            assert soap(addr, "GetSystemUpdateID", headers=headers).findtext(".//Id") == str(baseline)
            assert request(addr, "SUBSCRIBE", events, {**headers, "SID": sid, "TIMEOUT": "Second-20"})[1]["TIMEOUT"] == "Second-20"

            new_sample = shared / "another.mp3"
            new_sample.write_bytes(SAMPLE)
            if external:
                with contextlib.closing(sqlite3.connect(database)) as connection, connection:
                    connection.execute("INSERT INTO media VALUES (8, ?, ?, 'audio/mpeg', 80, 1)", (str(new_sample), new_sample.name))
            notify_headers, notify = callback.notifications.get(timeout=8)
            next_revision = (baseline + 1) % 2**32
            assert notify_headers["SEQ"] == "1" and notify.findtext(".//SystemUpdateID") == str(next_revision)
            assert soap(addr, "GetSystemUpdateID", headers=headers).findtext(".//Id") == str(next_revision)
            videos = soap(addr, "Search", '<ContainerID>0</ContainerID><SearchCriteria>upnp:class derivedfrom "Object.Item.VideoItem"</SearchCriteria>', headers)
            assert videos.findtext(".//TotalMatches") == "1"
            assert XML.fromstring(videos.findtext(".//Result"))[0].findtext("{*}title") == sample.name
            sorted_args = '<ObjectID>0</ObjectID><SortCriteria>-upnp:class,+dc:title</SortCriteria>'
            for _ in range(3):
                sorted_items = XML.fromstring(soap(addr, "Browse", sorted_args, headers).findtext(".//Result"))
                assert [item.findtext("{*}title") for item in sorted_items] == [sample.name, new_sample.name]
            assert request(addr, "UNSUBSCRIBE", events, {**headers, "SID": sid})[0] == 200
            assert request(addr, "SUBSCRIBE", events, {**headers, "SID": sid})[0] == 412
            observed = log.get(timeout=8)
            if not external and "(1 media)" in observed:
                observed = log.get(timeout=8)
            assert observed.startswith(f"catalog revision {next_revision} (2 media)"), observed
            if not external:
                with contextlib.closing(sqlite3.connect(database)) as connection:
                    assert connection.execute("SELECT id FROM media WHERE title = ?", (sample.name,)).fetchone() == (int(resource),)
        multicast = ", SSDP" if ssdp else ""
        print(f"{'External' if external else 'Managed'} SQLite, HTTP, GENA, hook, auth, playback{multicast} passed", flush=True)


def indexed(addr, count, timeout=10):
    deadline = time.monotonic() + timeout
    while True:
        response = soap(addr, "Browse", '<ObjectID>0</ObjectID><RequestedCount>0</RequestedCount>')
        result = XML.fromstring(response.findtext(".//Result"))
        if len(result) == count:
            return {item.findtext("{*}title"): item.find("{*}res") for item in result}
        assert time.monotonic() < deadline, (len(result), count)
        time.sleep(.05)


def managed_index(server_path, fixtures):
    with tempfile.TemporaryDirectory(prefix="dlna-managed-smoke-") as directory:
        root = Path(directory)
        share = root / "media"
        share.mkdir()
        cached_dir = share / "empty" / "nested"
        cached_dir.mkdir(parents=True)
        alias_dir = share / "zzz-alias" / "nested"
        if os.name != "nt":
            alias_dir.mkdir(parents=True)
        image = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a1boAAAAASUVORK5CYII=")
        (share / "renamed.bin").write_bytes(image)
        (share / "png-as-jpeg.jpg").write_bytes(image + bytes(512))
        transport_stream = bytearray(4 * 192)
        transport_stream[:4] = bytes.fromhex("ffd8ffe0")
        transport_stream[4::192] = b"\x47" * 4
        (share / "stream-as-jpeg.jpg").write_bytes(transport_stream)
        (share / "pretend.mp4").write_text("This is just text.")
        shallow_names, deep_names = [], []
        for folder in ("one", "two"):
            nested = share / folder / "deep"
            nested.mkdir(parents=True)
            for parent, name, names in ((nested.parent, f"{folder}.png", shallow_names),
                                        (nested, f"{folder}-deep.png", deep_names)):
                (parent / name).write_bytes(image)
                names.append(name)
        config = root / "dlna.toml"
        config.write_text(f'''[server]
bind = "127.0.0.1:0"
ssdp = false
[library]
roots = ["media"]
refresh_seconds = 1
[database]
kind = "sqlite"
path = "media/index.sqlite3"
[auth]
admin_token_env = "DLNA_SMOKE_ADMIN"
''', encoding="utf-8")
        expected = 1
        if fixtures:
            (share / "movie.bin").write_bytes((fixtures / "video.mp4").read_bytes())
            (share / "music.bin").write_bytes((fixtures / "audio.mp3").read_bytes())
            expected = 3
            for source, target in (("video.mkv", "webvideo.bin"), ("video-late.mkv", "late-tracks.bin"),
                                   ("audio-no-xing.mp3", "cbr-music.bin"), ("audio-long-id3.mp3", "long-tag.bin"),
                                   ("photo-exif.jpg", "photo.bin"), ("photo-late-exif.jpg", "late-photo.jpg"),
                                   ("photo-progressive.jpg", "progressive-photo.jpg")):
                if (fixtures / source).is_file():
                    (share / target).write_bytes((fixtures / source).read_bytes())
                    expected += 1
        expected += 2 + len(shallow_names) + len(deep_names)
        env = dict(os.environ, DLNA_SMOKE_ADMIN=ADMIN_TOKEN)
        admin = {"Authorization": "Bearer " + ADMIN_TOKEN}
        with running(server_path, config, env) as (addr, _):
            media = indexed(addr, expected)
            resource = media["renamed.bin"]
            assert resource.attrib["resolution"] == "1x1"
            assert resource.attrib["protocolInfo"].startswith("http-get:*:image/png:DLNA.ORG_OP=01;")
            assert media["png-as-jpeg.jpg"].attrib["protocolInfo"].startswith("http-get:*:image/png:")
            assert media["png-as-jpeg.jpg"].attrib["resolution"] == "1x1"
            assert media["stream-as-jpeg.jpg"].attrib["protocolInfo"].startswith("http-get:*:video/mp2t:")
            image_url = "/media/" + resource.text.rsplit("/", 1)[1]
            _, image_headers, _ = request(addr, "HEAD", image_url, {"getcontentFeatures.dlna.org": "1"})
            assert image_headers["transferMode.dlna.org"] == "Interactive"
            assert resource.attrib["protocolInfo"].endswith(image_headers["contentFeatures.dlna.org"])
            object_id = lambda name: int(media[name].text.rsplit("/", 1)[1])
            assert object_id("renamed.bin") < min(map(object_id, shallow_names))
            assert max(map(object_id, shallow_names)) < min(map(object_id, deep_names))
            for start in (2, 1, 3):
                page = soap(addr, "Browse", f'<ObjectID>0</ObjectID><StartingIndex>{start}</StartingIndex><RequestedCount>3</RequestedCount><SortCriteria>-dc:title</SortCriteria>')
                page_items = XML.fromstring(page.findtext(".//Result"))
                assert [item.findtext("{*}title") for item in page_items] == sorted(media, key=str.lower, reverse=True)[start:start + 3]
                assert page.findtext(".//NumberReturned") == "3" and page.findtext(".//TotalMatches") == str(expected)
            if fixtures:
                assert media["movie.bin"].attrib["resolution"] == "640x360"
                assert media["movie.bin"].attrib["duration"].startswith("0:00:18.")
                audio = next(res for res in media.values() if "audio/mpeg" in res.attrib["protocolInfo"])
                assert audio.attrib["duration"].startswith("0:00:18.")
                if "Probe Track" in media:
                    result = soap(addr, "Search", '<ContainerID>0</ContainerID><SearchCriteria>dc:title = "Probe Track"</SearchCriteria>')
                    item = XML.fromstring(result.findtext(".//Result"))[0]
                    assert item.findtext("{*}artist") == "Probe Artist" and item.findtext("{*}album") == "Probe Album"
                for name in ("webvideo.bin", "late-tracks.bin"):
                    if name in media:
                        assert media[name].attrib["resolution"] == "640x360"
                        assert media[name].attrib["duration"].startswith("0:00:18.")
                        assert media[name].attrib["protocolInfo"].startswith("http-get:*:video/x-matroska:")
                        path = "/media/" + media[name].text.rsplit("/", 1)[1]
                        assert request(addr, "HEAD", path)[1]["Content-Type"] == "video/x-matroska"
                if (fixtures / "audio-no-xing.mp3").is_file():
                    res = media["CBR without Xing"]
                    assert "audio/mpeg" in res.attrib["protocolInfo"]
                    assert res.attrib["duration"].startswith("0:00:18.")
                if (fixtures / "audio-long-id3.mp3").is_file():
                    res = media["Large ID3 Tag"]
                    assert "audio/mpeg" in res.attrib["protocolInfo"]
                    assert res.attrib["duration"].startswith("0:00:18.")
                    result = soap(addr, "Search", '<ContainerID>0</ContainerID><SearchCriteria>dc:title = "Large ID3 Tag"</SearchCriteria>')
                    item = XML.fromstring(result.findtext(".//Result"))[0]
                    assert item.findtext("{*}artist") == "Frame Artist" and item.findtext("{*}album") == "Frame Album"
                for name in ("photo.bin", "late-photo.jpg"):
                    if name in media:
                        assert media[name].attrib["resolution"] == "24x40"
                        result = soap(addr, "Search", f'<ContainerID>0</ContainerID><SearchCriteria>dc:title = "{name}"</SearchCriteria>')
                        assert XML.fromstring(result.findtext(".//Result"))[0].findtext("{*}date") == "2021-03-04T05:06:07"
                if "progressive-photo.jpg" in media:
                    assert media["progressive-photo.jpg"].attrib["resolution"] == "480x270"
            (share / "renamed.bin").rename(share / "moved.bin")
            moved = soap(addr, "Search", '<ContainerID>0</ContainerID><SearchCriteria>dc:title = "moved.bin"</SearchCriteria>')
            deadline = time.monotonic() + 8
            while moved.findtext(".//TotalMatches") != "1":
                assert time.monotonic() < deadline
                time.sleep(.05)
                moved = soap(addr, "Search", '<ContainerID>0</ContainerID><SearchCriteria>dc:title = "moved.bin"</SearchCriteria>')
            current = indexed(addr, expected)
            assert "renamed.bin" not in current
            page = soap(addr, "Browse", '<ObjectID>0</ObjectID><RequestedCount>0</RequestedCount><SortCriteria>-dc:title</SortCriteria>')
            assert [item.findtext("{*}title") for item in XML.fromstring(page.findtext(".//Result"))] == sorted(current, key=str.lower, reverse=True)
            added_dir = share / "added" / "nested"
            added_dir.mkdir(parents=True)
            (added_dir / "new-directory.bin").write_bytes(image)
            expected += 1
            first_url = indexed(addr, expected)["new-directory.bin"].text
            (share / "added").rename(share / "relocated")
            deadline = time.monotonic() + 8
            while indexed(addr, expected)["new-directory.bin"].text == first_url:
                assert time.monotonic() < deadline
                time.sleep(.05)
            (share / "relocated" / "nested" / "after-directory-move.bin").write_bytes(image)
            expected += 1
            assert "after-directory-move.bin" in indexed(addr, expected)

        changed = share / "png-as-jpeg.jpg"
        stamp = changed.stat()
        changed.write_bytes(image)
        os.utime(changed, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        (share / "offline-change.bin").write_bytes(image)
        (share / "zzz-offline-change.bin").write_bytes(image)
        (share / "stream-as-jpeg.jpg").unlink()
        (share / "one" / "deep" / "one-deep.png").unlink()
        if fixtures and (fixtures / "video.mkv").is_file():
            with contextlib.closing(sqlite3.connect(share / "index.sqlite3")) as db, db:
                db.execute("DELETE FROM catalog_state WHERE key='ebml_doc_type'")
                db.execute("UPDATE media SET mime='video/webm' WHERE title='webvideo.bin'")
        if os.name != "nt":
            alias_dir.rmdir()
            alias_dir.parent.rmdir()
            alias_dir.parent.symlink_to(cached_dir.parent, target_is_directory=True)
            private = root / "outside.png"
            private.write_bytes(image)
            (share / "moved.bin").unlink()
            (share / "moved.bin").symlink_to(private)
        with running(server_path, config, env) as (addr, _):
            cached = indexed(addr, expected)
            time.sleep(1.3)
            assert indexed(addr, expected, timeout=0)["moved.bin"].text == cached["moved.bin"].text
            if os.name != "nt":
                route = "/media/" + cached["moved.bin"].text.rsplit("/", 1)[1]
                assert request(addr, "GET", route)[0] == 404
            (cached_dir / "after-restart.bin").write_bytes(image)
            expected += 1
            assert "after-restart.bin" in indexed(addr, expected)
            assert request(addr, "POST", "/admin/refresh", admin)[0] == 200
            current = indexed(addr, expected - int(os.name != "nt"))
            assert {"offline-change.bin", "zzz-offline-change.bin"} <= current.keys()
            assert {"stream-as-jpeg.jpg", "one-deep.png"}.isdisjoint(current)
            assert current[changed.name].text == cached[changed.name].text
            assert int(current[changed.name].attrib["size"]) == len(image)
            if "webvideo.bin" in current:
                assert cached["webvideo.bin"].attrib["protocolInfo"].startswith("http-get:*:video/webm:")
                assert current["webvideo.bin"].attrib["protocolInfo"].startswith("http-get:*:video/x-matroska:")
                assert current["webvideo.bin"].text == cached["webvideo.bin"].text
    print("Managed index, metadata, directory watches and cached restart passed", flush=True)


class CallbackServer(http.server.ThreadingHTTPServer):
    def __init__(self, ip):
        super().__init__((ip, 0), Callback)
        self.notifications = Queue()

    def __enter__(self):
        Thread(target=self.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *_):
        self.shutdown()
        self.server_close()


def large_catalog(server, count=100_000, unpaged=False):
    with tempfile.TemporaryDirectory(prefix="dlna-large-") as directory:
        root = Path(directory)
        share = root / "media"
        share.mkdir()
        sample = share / "sample.jpg"
        sample.write_bytes(SAMPLE)
        with contextlib.closing(sqlite3.connect(root / "catalog.sqlite")) as db, db:
            db.execute("CREATE TABLE media(id INTEGER PRIMARY KEY,path TEXT,title TEXT,mime TEXT,size INTEGER,modified_unix INTEGER)")
            db.execute("""WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<?)
                          INSERT INTO media SELECT id, ?, printf('cover-%06d.jpg', (id*7919)%?+1), 'image/jpeg', ?, 1 FROM ids""",
                       (count, str(sample), count, len(SAMPLE)))
        config = root / "server.toml"
        config.write_text('''[server]
bind = "127.0.0.1:0"
ssdp = false
[library]
roots = ["media"]
[database]
kind = "sqlite"
scan = false
path = "catalog.sqlite"
''', encoding="utf-8")
        with running(server, config, os.environ.copy(), startup_timeout=90) as (addr, _):
            for index in (count // 2, count // 2 + 1000, count * 3 // 4):
                result = soap(addr, "Browse", f'<ObjectID>0</ObjectID><StartingIndex>{index}</StartingIndex><RequestedCount>1</RequestedCount><SortCriteria>-dc:title</SortCriteria>')
                assert result.findtext(".//TotalMatches") == str(count)
                assert XML.fromstring(result.findtext(".//Result"))[0].findtext("{*}title") == f"cover-{count - index:06d}.jpg"
            found = soap(addr, "Search", '<ContainerID>0</ContainerID><SearchCriteria>dc:title = "COVER-000001.JPG"</SearchCriteria>')
            assert found.findtext(".//TotalMatches") == "1"
            assert XML.fromstring(found.findtext(".//Result"))[0].findtext("{*}title") == "cover-000001.jpg"
            if unpaged:
                all_items = soap(addr, "Browse", '<ObjectID>0</ObjectID><RequestedCount>0</RequestedCount>')
                assert all_items.findtext(".//NumberReturned") == str(count)
                assert len(XML.fromstring(all_items.findtext(".//Result"))) == count
    print(f"Loaded, served sorted pages, and searched {count:,} rows", flush=True)
    if unpaged:
        print(f"Returned all {count:,} rows in one Browse response", flush=True)


@contextlib.contextmanager
def running(server, config, env, startup_timeout=15):
    flags = subprocess.CREATE_NEW_PROCESS_GROUP if os.name == "nt" else 0
    process = subprocess.Popen([server, config], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                               text=True, encoding="utf-8", errors="replace", creationflags=flags)
    log = Queue()
    def capture():
        for line in process.stdout:
            log.put(line.strip())
    thread = Thread(target=capture, daemon=True)
    thread.start()
    try:
        # The initial injected hook can run just before or just after the listener logs its address.
        startup = []
        while len(startup) < 2:
            try:
                startup.append(log.get(timeout=startup_timeout))
            except Empty:
                raise AssertionError((process.poll(), startup)) from None
        listener = next(line for line in startup if line.startswith("dlna-lite listening"))
        host, port = re.search(r"http://([0-9.]+):(\d+)", listener).groups()
        yield (host, int(port)), log
    finally:
        if process.poll() is None:
            if os.name == "nt":
                try:
                    process.send_signal(signal.CTRL_BREAK_EVENT)
                except OSError:
                    process.terminate()
            else:
                process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        thread.join(timeout=3)
        process.stdout.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, default=Path("target/debug/dlna-lite" + (".exe" if os.name == "nt" else "")))
    parser.add_argument("--fixtures", type=Path, help="also verify metadata from an 18-second 640x360 video.mp4 and an 18-second audio.mp3")
    parser.add_argument("--ssdp", action="store_true", help="also exercise IPv4 multicast on the default interface")
    parser.add_argument("--large-catalog", action="store_true", help="verify loading and sorted browsing of 100,000 rows")
    options = parser.parse_args()
    server = options.server.resolve()
    run(server, external=False, ssdp=options.ssdp)
    run(server, external=True, ssdp=options.ssdp)
    managed_index(server, options.fixtures)
    if options.large_catalog:
        large_catalog(server)
        large_catalog(server, count=30_000, unpaged=True)
