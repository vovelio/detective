import asyncio
import os
import socket
import subprocess
from pathlib import Path
from uuid import uuid4

import httpx
import pytest
import pytest_asyncio

from .test_api import client as api_client
from .test_api import identity, room
from .test_board import digest, note, transform


@pytest_asyncio.fixture
async def rust(pg):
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

        yield origin
    finally:
        process.terminate()
        try:
            await asyncio.to_thread(process.wait, timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            await asyncio.to_thread(process.wait, timeout=5)


@pytest.mark.asyncio
async def test_cookie_and_membership_survive_switching_python_and_rust(live, rust):
    origin = rust
    route = "/api/v1/sessions"
    async with httpx.AsyncClient() as client:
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


@pytest.mark.asyncio
async def test_game_can_continue_on_either_backend(pg, live, rust):
    options = {"base_url": live.origin, "transport": False}
    async with (
        api_client(pg, **options) as host,
        api_client(pg, **options) as guest,
        api_client(pg, **options) as outsider,
    ):
        code = await room(host, guest)
        path = f"/api/v1/rooms/{code}"

        async def read(client, server, endpoint="snapshot"):
            response = await client.get(f"{server}{path}/{endpoint}")
            assert response.status_code == 200
            return response.json()

        async def mutate(client, server, endpoint, data, headers=None):
            return await client.post(
                f"{server}{path}/{endpoint}",
                json=data,
                headers={"Origin": server, **(headers or {})},
            )

        async def act(client, server, kind, revision, payload=None):
            data = {**identity(revision), "type": kind, "payload": payload or {}}
            response = await mutate(client, server, "actions", data)
            assert response.status_code == 200
            return response.json()["revision"], data, response.json()

        assert digest(await read(host, rust)) == digest(await read(host, live.origin))
        assert (await outsider.get(rust + path + "/snapshot")).status_code == 403
        assert (await host.get(rust + path + "/result")).status_code == 409

        # Both implementations race the same request against the same room. Only one deals.
        start_id = identity(0)
        started = await asyncio.gather(
            mutate(host, live.origin, "start", start_id),
            mutate(host, rust, "start", start_id),
        )
        assert [response.status_code for response in started] == [200, 200]
        assert started[0].json() == started[1].json()
        assert started[0].json()["revision"] == 1
        assert digest(await read(guest, rust)) == digest(await read(guest, live.origin))

        denied = await mutate(
            host,
            rust,
            "actions",
            {**identity(1), "type": "begin_play"},
            {"X-CSRF-Token": "invalid"},
        )
        assert denied.status_code == 403
        revision, begin, receipt = await act(host, rust, "begin_play", 1)
        replay = await mutate(host, live.origin, "actions", begin)
        assert replay.status_code == 200 and replay.json() == receipt
        conflict = await mutate(host, rust, "actions", {**begin, "expected_revision": revision})
        assert conflict.status_code == 409
        assert conflict.json()["error"]["code"] == "ACTION_ID_REUSED"

        revision, _, _ = await act(host, live.origin, "board_mutation", revision, note())
        players = {
            (await read(player, live.origin))["private"]["hand"][0]["id"]: player
            for player in (host, guest)
        }
        assert len(players) == 2
        assert digest(await read(host, rust)) == digest(await read(host, live.origin))
        host_id = (await host.get(live.origin + path)).json()["member_id"]
        for index in range(100):
            view = await read(host, rust)
            if view["phase"] == "DISCUSSION":
                break
            player = host if view["active_player_id"] == host_id else guest
            target = rust if index % 2 == 0 else live.origin
            hand = (await read(player, target))["private"]["hand"]
            revision, _, _ = await act(
                player,
                target,
                "play_card",
                revision,
                {
                    "card_id": hand[0]["id"],
                    "mode": "discard",
                    "confirmed": True,
                },
            )
        else:
            pytest.fail("Fixture never reached DISCUSSION")
        revision, _, _ = await act(guest, rust, "propose_finish", revision)
        revision, _, _ = await act(host, live.origin, "confirm_finish", revision)
        questions = (await read(host, rust))["questions"]
        for question in questions:
            revision, _, _ = await act(
                guest,
                rust,
                "answer",
                revision,
                {
                    "question_id": question["id"],
                    "option_id": question["options"][0]["id"],
                },
            )
        revision, _, _ = await act(host, live.origin, "submit_answers", revision)
        private_host = (await read(host, rust))["private"]
        private_guest = (await read(guest, rust))["private"]
        assert "answer_key" in private_host and "answer_key" not in private_guest
        for question in questions:
            revision, _, _ = await act(
                host,
                rust,
                "review_answer",
                revision,
                {
                    "question_id": question["id"],
                    "correct": True,
                },
            )
        revision, _, _ = await act(host, live.origin, "finish_game", revision)
        result = await read(guest, rust, "result")
        assert result["phase"] == "FINISHED" and result["revision"] == revision
        assert result["result"]["score"] == len(questions) * 2
        assert digest(result) == digest(await read(guest, live.origin, "result"))


@pytest.mark.asyncio
async def test_rust_lobby_and_board_remain_readable_in_python(pg, live, rust):
    options = {"base_url": live.origin, "transport": False}
    async with api_client(pg, **options) as host, api_client(pg, **options) as guest:
        created = await host.post(
            rust + "/api/v1/rooms",
            headers={"Origin": rust},
            json={"nickname": "  Straße  "},
        )
        assert created.status_code == 200
        path = "/api/v1/rooms/" + created.json()["code"]
        denied = await guest.post(live.origin + path + "/join", json={"nickname": "STRASSE"})
        assert denied.status_code == 409 and denied.json()["error"]["code"] == "NICKNAME_TAKEN"
        joined = await guest.post(
            rust + path + "/join", headers={"Origin": rust}, json={"nickname": "Гость"}
        )
        assert joined.status_code == 200
        assert [p["nickname"] for p in joined.json()["players"]] == ["Straße", "Гость"]
        catalog = await guest.get(rust + path + "/cases")
        assert catalog.status_code == 200
        assert catalog.json() == (await guest.get(live.origin + path + "/cases")).json()
        selected = await host.post(
            rust + path + "/cases/select",
            headers={"Origin": rust},
            json={"case_id": "envelope-demo"},
        )
        assert selected.status_code == 200
        assert selected.json() == (await host.get(live.origin + path)).json()
        assert (
            await host.post(rust + path + "/start", headers={"Origin": rust}, json=identity(0))
        ).status_code == 200
        create_note = {
            **identity(0),
            "type": "board_mutation",
            "payload": note("Проверка ✓"),
        }
        # Independent board objects only require a non-future game revision.
        command = await guest.post(
            rust + path + "/actions", headers={"Origin": rust}, json=create_note
        )
        assert command.status_code == 200
        assert command.json()["revision"] == 2
        redo = await guest.post(live.origin + path + "/actions", json=create_note)
        assert redo.status_code == 200 and digest(redo.json()) == digest(command.json())
        old = await guest.get(live.origin + path + "/snapshot")
        new = await guest.get(rust + path + "/snapshot")
        assert old.status_code == new.status_code == 200
        assert digest(old.json()) == digest(new.json())
        assert any(o["kind"] == "note" for o in new.json()["board"]["objects"])

        note_id = create_note["payload"]["object_id"]
        arrow_id, stroke_id = str(uuid4()), str(uuid4())
        card_id = new.json()["published"][0]["card"]["id"]
        points = [{"x": 10, "y": 20}, {"x": 30, "y": 40}]
        for payload in [
            transform(card_id),
            {
                "op": "note_update",
                "object_id": note_id,
                "expected_version": 1,
                "x": 3,
                "y": 4,
                "text": "Изменение",
            },
            {"op": "stroke_create", "object_id": stroke_id, "points": points},
            {"op": "arrow_create", "object_id": arrow_id, "from": points[0], "to": points[1]},
            {
                "op": "arrow_update",
                "object_id": arrow_id,
                "expected_version": 1,
                "from": points[1],
                "to": points[0],
            },
            {"op": "object_delete", "object_id": stroke_id, "expected_version": 1},
        ]:
            command = {**identity(0), "type": "board_mutation", "payload": payload}
            response = await guest.post(
                rust + path + "/actions", headers={"Origin": rust}, json=command
            )
            assert response.status_code == 200, (payload["op"], response.status_code)
            old = await guest.get(live.origin + path + "/snapshot")
            new = await guest.get(rust + path + "/snapshot")
            assert old.status_code == new.status_code == 200
            assert digest(old.json()) == digest(new.json())
