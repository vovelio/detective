"""Python-side checks for the golden data consumed by the Rust migration."""

import asyncio
import json
from pathlib import Path
from random import Random
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch
from uuid import UUID

from detective.api import service
from detective.api.config import Settings
from detective.api.contracts import ActionIdentity
from detective.api.security import csrf_token, token_hash
from detective.game_engine import Player, apply, create_game, dump_state, restore_state
from detective.game_engine import commands as c

ROOT = Path(__file__).resolve().parents[1]
FIXTURE_PATH = ROOT / "tests/fixtures/rust_parity_v1.json"


class CaptureFingerprint:
    """Record the hash compared by execute when replaying a persisted receipt."""

    def __init__(self):
        self.value = None

    def __ne__(self, computed):
        self.value = computed
        return False


async def operation_hash(operation):
    fingerprint = CaptureFingerprint()
    receipt = {"revision": operation["expected_revision"] + 1}
    db = AsyncMock()
    db.scalar.return_value = SimpleNamespace(request_hash=fingerprint, result_json=receipt)
    with (
        patch.object(service.repo, "room_by_code", AsyncMock()),
        patch.object(service.repo, "membership", AsyncMock()),
        patch.object(
            service.repo, "game_for", AsyncMock(return_value=SimpleNamespace(id=UUID(int=1)))
        ),
    ):
        actual = await service.execute(
            db,
            "TEST",
            UUID(int=2),
            ActionIdentity(
                client_action_id=UUID(int=3),
                expected_revision=operation["expected_revision"],
            ),
            service.board.decode(operation["payload"])
            if operation["type"] == "board_mutation"
            else c.StartGame(),
            operation["type"],
            operation["payload"],
        )
    assert actual == receipt
    assert fingerprint.value is not None
    return fingerprint.value


def auth_values(inputs):
    settings = Settings(
        database_url="postgresql+asyncpg://unused",
        token_hash_pepper=inputs["pepper"],
        allowed_origins=("https://localhost",),
        case_storage_path=Path("/unused"),
    )
    session = SimpleNamespace(id=UUID(inputs["session_id"]))
    return {
        "token_hash": token_hash(inputs["cookie_token"], settings),
        "csrf_token": csrf_token(session, settings),
    }


def game_envelope(inputs):
    manifest = json.loads((ROOT / inputs["manifest"]).read_text())
    state = create_game(
        inputs["game_id"],
        manifest,
        tuple(Player(p["id"], p["nickname"]) for p in inputs["players"]),
        inputs["host_id"],
    )
    state = apply(state, inputs["host_id"], c.StartGame(), rng=Random(inputs["seed"])).state
    return json.loads(dump_state(state))


def test_golden_operation_hashes():
    fixture = json.loads(FIXTURE_PATH.read_text())
    for vector in fixture["operations"]:
        assert asyncio.run(operation_hash(vector["input"])) == vector["sha256"], vector["name"]


def test_golden_authentication():
    fixture = json.loads(FIXTURE_PATH.read_text())["authentication"]
    assert auth_values(fixture["input"]) == fixture["expected"]


def test_golden_game_jsonb_envelope():
    fixture = json.loads(FIXTURE_PATH.read_text())["game"]
    assert game_envelope(fixture["input"]) == fixture["envelope"]
    restored = restore_state(json.dumps(fixture["envelope"], ensure_ascii=False))
    assert json.loads(dump_state(restored)) == fixture["envelope"]
