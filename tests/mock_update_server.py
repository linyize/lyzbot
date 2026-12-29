#!/usr/bin/env python3
"""Mock GitHub Releases API + 下载源（tests/verify_update.sh 用）。

用法: mock_update_server.py <tarball> <portfile>
env:
  MOCK_ASSET   资产文件名（由脚本按平台算好传入）
  MOCK_TAG     tag 名（默认 v9.9.9）
  MOCK_DIGEST  ok（真实 sha256）| bad（全 0，模拟镜像投毒/损坏）
  MOCK_DIRECT  live（browser_download_url 指向本 mock /direct/）| dead（指向拒绝连接的端口）
对 /.../releases/latest 与 /.../releases/tags/<tag> 返回 release JSON；
/mirror/<name> 与 /direct/<name> 返回 tarball 字节。
"""
import hashlib
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

tarball = sys.argv[1]
portfile = sys.argv[2]
asset_name = os.environ["MOCK_ASSET"]
tag = os.environ.get("MOCK_TAG", "v9.9.9")
ver = tag.lstrip("v")
digest_ok = os.environ.get("MOCK_DIGEST", "ok") == "ok"
direct_live = os.environ.get("MOCK_DIRECT", "dead") == "live"

data = open(tarball, "rb").read()
real_sha = hashlib.sha256(data).hexdigest()
digest = "sha256:" + (real_sha if digest_ok else "0" * 64)


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        port = self.server.server_address[1]
        if self.path.endswith("/releases/latest") or "/releases/tags/" in self.path:
            url = (
                f"http://127.0.0.1:{port}/direct/{asset_name}"
                if direct_live
                else f"http://127.0.0.1:1/dead/{asset_name}"
            )
            # 非 latest 的 tags 路径只回 404（测试不需要按 tag 查）
            if "/releases/tags/" in self.path and not self.path.endswith(f"/tags/{tag}"):
                self.send(404, b'{"message":"Not Found"}')
                return
            rel = {
                "tag_name": tag,
                "body": "mock release notes\nsecond line",
                "assets": [
                    {
                        "name": asset_name,
                        "browser_download_url": url,
                        "size": len(data),
                        "digest": digest,
                    }
                ],
            }
            self.send(200, json.dumps(rel).encode())
        elif self.path.startswith("/mirror/") or self.path.startswith("/direct/"):
            if self.path.rsplit("/", 1)[-1] == asset_name:
                self.send(200, data, "application/octet-stream")
            else:
                self.send(404, b"not found", "text/plain")
        else:
            self.send(404, b'{"message":"Not Found"}')


srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
with open(portfile, "w") as f:
    f.write(str(srv.server_address[1]))
srv.serve_forever()
