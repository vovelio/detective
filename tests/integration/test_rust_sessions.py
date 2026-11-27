import asyncio
import os
import socket
import subprocess
from pathlib import Path

import httpx
import pytest


@pytest.mark.asyncio
async def test_cookie_and_membership_survive_switching_python_and_rust(pg, live):
    executable = os.environ.get("DETECTIVE_RUST_BIN")
    if executable is None:
        pytest.skip("Set DETECTIVE_RUST_BIN to the local Rust executable")
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    origin = f"http://127.0.0.1:{port}"
    process = subprocess.Popen(
        [Path(executable).resolve()],
        env={
            **pg.env,
            "DETECTIVE_RUST_ADDR": f"127.0.0.1:{port}",
            "DETECTIVE_RUST_SESSION_ORIGIN": origin,
        },
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    route = "/api/v1/sessions"

    try:
        async with httpx.AsyncClient() as client:
            for _ in range(100):
                assert process.poll() is None
                try:
                    if (await client.get(origin + "/health/ready")).status_code == 200:
                        break
                except httpx.TransportError:
                    pass
                await asyncio.sleep(0.05)
            else:
                pytest.fail("Rust did not become ready")

            rust_session = await client.post(origin + route, json={}, headers={"Origin": origin})
            assert rust_session.status_code == 200
            assert rust_session.json()["rooms"] == []
            assert "HttpOnly" in rust_session.headers["set-cookie"]
            assert rust_session.headers["cache-control"] == "no-store, private"
            python_session = await client.post(
                live.origin + route, json={}, headers={"Origin": live.origin}
            )
            assert python_session.status_code == 200
            assert python_session.json() == rust_session.json()
            assert "set-cookie" not in python_session.headers

            created = await client.post(
                live.origin + "/api/v1/rooms",
                json={"nickname": "Проверка"},
                headers={
                    "Origin": live.origin,
                    "X-CSRF-Token": rust_session.json()["csrf_token"],
                },
            )
            assert created.status_code == 200
            rust_existing = await client.post(origin + route, json={}, headers={"Origin": origin})
            python_existing = await client.post(
                live.origin + route, json={}, headers={"Origin": live.origin}
            )
            assert rust_existing.status_code == python_existing.status_code == 200
            assert rust_existing.json() == python_existing.json()
            assert len(rust_existing.json()["rooms"]) == 1
            assert "set-cookie" not in rust_existing.headers
            denied = await client.post(origin + route, json={}, headers={"Origin": live.origin})
            assert denied.status_code == 403
            assert denied.json()["error"]["code"] == "ORIGIN_DENIED"
            invalid = await client.post(
                origin + route,
                json={},
                headers={"Origin": origin, "Cookie": f"detective_session={'x' * 43}"},
            )
            assert invalid.status_code == 401
            assert invalid.json()["error"]["code"] == "SESSION_EXPIRED_OR_INVALID"
            assert "set-cookie" not in invalid.headers

        async with httpx.AsyncClient() as outsider:
            original = await outsider.post(
                live.origin + route, json={}, headers={"Origin": live.origin}
            )
            resumed = await outsider.post(origin + route, json={}, headers={"Origin": origin})
            assert original.status_code == resumed.status_code == 200
            assert resumed.json() == original.json()
            assert resumed.json()["rooms"] == []
            assert "set-cookie" not in resumed.headers
    finally:
        process.terminate()
        try:
            await asyncio.to_thread(process.wait, timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            await asyncio.to_thread(process.wait, timeout=5)
