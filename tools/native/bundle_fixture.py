"""Temporary mTLS discovery and per-node SNI routing for an owned local cluster."""

import asyncio
import contextlib
import json
import ssl
from zipfile import ZipFile


async def check_bundle(root, host_id, port, probe):
    def server_tls(name):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(root / "tls.crt", root / "tls.key")
        context.load_verify_locations(cafile=root / "ca.crt")
        context.verify_mode = ssl.CERT_REQUIRED

        def require_sni(sock, actual, ctx):
            if actual != name:
                return ssl.ALERT_DESCRIPTION_UNRECOGNIZED_NAME

        context.sni_callback = require_sni
        return context

    async def forward(reader, writer):
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()

    async def route(reader, writer):
        tasks = []
        try:
            if writer.get_extra_info("ssl_object").version() != "TLSv1.2":
                return
            upstream, out = await asyncio.open_connection("127.0.0.1", port)
            tasks = [
                asyncio.create_task(forward(reader, out)),
                asyncio.create_task(forward(upstream, writer)),
            ]
            await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        finally:
            writer.close()
            if tasks:
                out.close()
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)

    async def metadata(reader, writer):
        try:
            if writer.get_extra_info("ssl_object").version() != "TLSv1.2":
                return
            header = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            if not header.startswith(b"GET /metadata "):
                return
            body = json.dumps(
                {
                    "contact_info": {
                        "local_dc": "datacenter1",
                        "sni_proxy_address": f"127.0.0.1:{proxy_port}",
                        "contact_points": [host_id],
                    }
                }
            ).encode()
            writer.write(
                f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
                + body
            )
            await writer.drain()
        finally:
            writer.close()

    async with contextlib.AsyncExitStack() as stack:

        async def serve(handler, name):
            server = await asyncio.start_server(
                handler, "127.0.0.1", 0, ssl=server_tls(name), ssl_handshake_timeout=5
            )
            await stack.enter_async_context(server)
            return server.sockets[0].getsockname()[1]

        proxy_port = await serve(route, host_id)
        meta_port = await serve(metadata, "localhost")
        path = root / "bundle.zip"
        with ZipFile(path, "x") as bundle:
            bundle.writestr(
                "config.json", json.dumps({"host": "localhost", "port": meta_port})
            )
            for name, source in [
                ("ca.crt", "ca.crt"),
                ("cert", "client.crt"),
                ("key", "client.key"),
            ]:
                bundle.write(root / source, name)
        await asyncio.to_thread(probe, path)
