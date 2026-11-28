import json
from copy import deepcopy
from pathlib import Path

import pytest
from jsonschema import Draft202012Validator, FormatChecker, ValidationError

DOCS = Path(__file__).resolve().parents[1] / "docs"
SCHEMA = json.loads((DOCS / "schema/detective-protocol-v2.schema.json").read_text())
FRAMES = json.loads((DOCS / "examples/protocol-v2.json").read_text())


def validator(direction):
    return Draft202012Validator(
        {**SCHEMA, "$ref": f"#/$defs/{direction}"},
        format_checker=FormatChecker(),
    )


def test_schema_is_draft_2020_12():
    Draft202012Validator.check_schema(SCHEMA)


@pytest.mark.parametrize(
    ("direction", "name"),
    [(direction, name) for direction, fixtures in FRAMES.items() for name in fixtures],
)
def test_contract_fixture(direction, name):
    validator(direction).validate(FRAMES[direction][name])


@pytest.mark.parametrize(
    ("direction", "name", "path", "value"),
    [
        ("client_frame", "resume", ("protocol_version",), 1),
        ("client_frame", "resume", ("seq",), -1),
        ("client_frame", "resume", ("epoch",), "not-an-epoch"),
        ("client_frame", "cursor", ("member_id",), "forged-sender"),
        ("client_frame", "cursor", ("data", "payload", "x"), 1_000_001),
        ("client_frame", "cursor", ("data", "payload", "text"), "extra payload"),
        ("client_frame", "stroke_append", ("data", "payload", "offset"), 0),
        ("client_frame", "stroke_append", ("data", "payload", "points"), [{"x": 0, "y": 0}] * 33),
        ("client_frame", "stroke_end", ("data", "payload", "segments"), []),
        ("client_frame", "stroke_end", ("data", "payload", "author_id"), "spoofed"),
        ("client_frame", "stroke_end", ("expected_revision",), "4"),
        ("client_frame", "eraser_end", ("data", "payload", "samples", 0, "radius"), 0),
        ("server_frame", "ack_committed", ("result", "code"), "ROOM_BUSY"),
        ("server_frame", "ack_rejected", ("result", "code"), "reflected user input"),
        ("server_frame", "ack_rejected", ("result", "code"), "ROOM_BUSY"),
        ("server_frame", "empty_personal_delta", ("set", "deck"), ["hidden-card"]),
        ("server_frame", "review", ("set", "private", "other_player_hand"), []),
        ("server_frame", "playing", ("set", "phase"), "FINAL_QUESTIONS"),
        ("server_frame", "board_commit", ("board_upsert", 0, "payload", "color"), "url(test)"),
        ("server_frame", "board_erase", ("board_remove",), ["card:start-card"]),
        ("snapshot", "bootstrap", ("view", "csrf_token"), "must never be serialized"),
    ],
)
def test_rejects_malformed_or_untrusted_fields(direction, name, path, value):
    frame = deepcopy(FRAMES[direction][name])
    item = frame
    for key in path[:-1]:
        item = item[key]
    item[path[-1]] = value
    with pytest.raises(ValidationError):
        validator(direction).validate(frame)


def test_preview_direction_requires_authenticated_sender_only_on_server():
    with pytest.raises(ValidationError):
        validator("server_frame").validate(FRAMES["client_frame"]["stroke_append"])
    with pytest.raises(ValidationError):
        validator("client_frame").validate(FRAMES["server_frame"]["preview"])
