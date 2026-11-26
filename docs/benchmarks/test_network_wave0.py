"""Measure v1 preview and confirmed updates over loopback."""

import asyncio
import json
import random
import statistics
from time import perf_counter

import pytest

from tests.integration.test_api import playing_room, snapshot
from tests.integration.test_board import board, note, transform
from tests.integration.test_realtime import peers, receive_type, ws

pytest_plugins = ["tests.integration.conftest"]


def stats(xs):
    return tuple(
        round(x, 2)
        for x in (min(xs), statistics.median(xs), statistics.quantiles(xs, n=100)[94], max(xs))
    )


@pytest.mark.asyncio
async def test_baseline(pg, live):
    async with peers(pg, live) as (host, guest):
        code = await playing_room(host, guest)
        view = await snapshot(host, code)
        cid = view["published"][0]["card"]["id"]
        path = f"/api/v1/rooms/{code}/snapshot"
        rng = random.Random(13)
        async with ws(host, code) as a, ws(guest, code) as b:
            await receive_type(a, "hello")
            await receive_type(b, "hello")
            commits, notify, fetch, total, sizes, previews = [], [], [], [], [], []
            for i in range(24):
                await asyncio.sleep(rng.random() * 0.26)
                t0 = perf_counter()
                payload = {
                    "protocol_version": 1,
                    "type": "card_preview",
                    "card_id": cid,
                    "version": i,
                    "x": 125 + i,
                    "y": -80,
                    "rotation": 0,
                }
                await a.send(json.dumps(payload, separators=(",", ":")))
                await receive_type(b, "card_preview")
                previews.append((perf_counter() - t0) * 1000)
                t0 = perf_counter()
                res = await board(host, code, transform(cid, i, x=125 + i))
                assert res.status_code == 200
                t1 = perf_counter()
                event = await receive_type(b, "state_changed")
                t2 = perf_counter()
                view_response = await guest.get(path)
                t3 = perf_counter()
                assert view_response.json()["revision"] == event["revision"]
                commits.append((t1 - t0) * 1000)
                notify.append((t2 - t1) * 1000)
                fetch.append((t3 - t2) * 1000)
                total.append((t3 - t0) * 1000)
                sizes.append(len(view_response.content))
            print(
                "ms min/p50/p95/max preview/commit/notify/fetch/total",
                *[stats(x) for x in [previews, commits, notify, fetch, total]],
            )
            print("snapshot initial size range", min(sizes), max(sizes))
            for _ in range(50):
                assert (await board(host, code, note())).status_code == 200
            print("snapshot after 50 notes", len((await guest.get(path)).content))
