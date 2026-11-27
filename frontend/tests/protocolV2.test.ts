import assert from "node:assert/strict";
import test from "node:test";

import {
  applyDeltaV2,
  type AppliedSnapshotV2,
  type BoardObjectV2,
  type DeltaV2,
  type GameSnapshotV2,
} from "../src/protocolV2.ts";

const epoch = "423bdf53-46b3-42b6-95c9-54bec56fea0d";
const member = "9ea629be-3b4c-4631-9394-d84d5877ce9a";
const strokeId = "7524900f-b6db-41ea-81e2-b6035ba0b4ff";
const fragmentId = "ef72a181-025f-44ad-b3de-5950c7d0ca26";

function playing(): AppliedSnapshotV2 & { view: GameSnapshotV2 } {
  return {
    watermark: { epoch, seq: 5, revision: 4 },
    view: {
      revision: 4,
      phase: "PLAYING",
      game_id: "12ee8b49-a04b-4007-bd25-f223ce3185a8",
      host_id: member,
      players: [{ id: member, nickname: "Сыщик", hand_count: 1 }],
      active_player_id: member,
      turn_order: [member],
      deck_count: 15,
      discarded_count: 0,
      case: {
        id: "case",
        meta: {
          title: "Дело",
          author: "Автор",
          summary: "Введение",
          difficulty: "easy",
          estimated_minutes: 20,
          min_players: 2,
          max_players: 8,
        },
      },
      intro: { text: "", public_goal: "" },
      published: [
        {
          card: { id: "start-card", title: "Улика", blocks: [] },
          position: { x: 0, y: 0 },
        },
      ],
      finish_proposed_by: null,
      answers: [],
      assets: [],
      private: { hand: [], assets: [] },
      board: {
        objects: [
          {
            id: "card:start-card",
            kind: "card_position",
            version: 0,
            payload: { card_id: "start-card", x: 0, y: 0, rotation: 0 },
          },
        ],
      },
    },
  };
}

function lobby(): AppliedSnapshotV2 {
  return {
    watermark: { epoch, seq: 0, revision: 0 },
    view: {
      code: "ABCD",
      member_id: member,
      host_id: member,
      selected_case_id: "case",
      players: [{ id: member, nickname: "Сыщик", seat: 0 }],
      phase: "LOBBY",
      revision: 0,
    },
  };
}

function delta(overrides: Partial<DeltaV2> = {}): DeltaV2 {
  return {
    protocol_version: 2,
    type: "delta",
    epoch,
    seq: 6,
    revision: 5,
    set: {},
    unset: [],
    board_upsert: [],
    board_remove: [],
    closed_gesture_ids: [],
    catalog_invalidated: false,
    ...overrides,
  };
}

function stroke(id: string, revision: number): BoardObjectV2 {
  return {
    id,
    version: 1,
    kind: "stroke",
    payload: {
      points: [
        { x: 0, y: 0 },
        { x: 1, y: 1 },
      ],
      author_id: member,
      color: "default",
      width: 3,
      revision,
    },
  };
}

test("applies a card position without replacing its card or personal hand", () => {
  const initial = playing();
  const result = applyDeltaV2(
    initial,
    delta({
      board_upsert: [
        {
          id: "card:start-card",
          version: 1,
          kind: "card_position",
          payload: { card_id: "start-card", x: 20, y: -15, rotation: 90 },
        },
      ],
    }),
  );
  assert.equal(result.status, "applied");
  assert.equal(result.catalogInvalidated, false);
  assert.deepEqual(result.state.watermark, { epoch, seq: 6, revision: 5 });
  assert.ok("published" in result.state.view);
  assert.equal(result.state.view.revision, 5);
  assert.strictEqual(result.state.view.private, initial.view.private);
  assert.strictEqual(
    result.state.view.published[0].card,
    initial.view.published[0].card,
  );
  assert.deepEqual(result.state.view.published[0].position, { x: 20, y: -15 });
  assert.deepEqual(initial.view.published[0].position, { x: 0, y: 0 });
});

test("applies a stroke then atomically replaces it with the eraser fragment", () => {
  const start = applyDeltaV2(
    playing(),
    delta({
      board_upsert: [stroke(strokeId, 5)],
      closed_gesture_ids: [strokeId],
    }),
  );
  assert.equal(start.status, "applied");
  assert.deepEqual(start.closedGestureIds, [strokeId]);
  const erased = applyDeltaV2(
    start.state,
    delta({
      seq: 7,
      revision: 6,
      board_upsert: [stroke(fragmentId, 6)],
      board_remove: [strokeId],
    }),
  );
  assert.equal(erased.status, "applied");
  assert.ok("board" in erased.state.view);
  assert.deepEqual(
    erased.state.view.board?.objects.map(({ id }) => id),
    ["card:start-card", fragmentId],
  );
  assert.ok("board" in start.state.view);
  assert.ok(start.state.view.board?.objects.some(({ id }) => id === strokeId));
});

test("catalog-only lobby publication advances only the stream counter", () => {
  const initial = lobby();
  const result = applyDeltaV2(
    initial,
    delta({ seq: 1, revision: 0, catalog_invalidated: true }),
  );
  assert.equal(result.status, "applied");
  assert.equal(result.catalogInvalidated, true);
  assert.equal(result.state.watermark.seq, 1);
  assert.equal(result.state.watermark.revision, 0);
  assert.deepEqual(result.state.view, initial.view);
});

test("starts from the lobby with an atomic view change", () => {
  const { board, revision, ...fields } = playing().view;
  assert.ok(board && revision === 4);
  const result = applyDeltaV2(
    lobby(),
    delta({
      seq: 1,
      revision: 1,
      set: { ...fields, phase: "INTRO" },
      unset: ["code", "member_id", "selected_case_id"],
      board_upsert: board.objects,
    }),
  );
  assert.equal(result.status, "applied");
  assert.equal(result.state.view.phase, "INTRO");
  assert.ok(!("code" in result.state.view));
  assert.ok("board" in result.state.view);
  assert.deepEqual(result.state.view.board, board);
});

test("advances over an empty personal delta while preserving board and published references", () => {
  const initial = playing();
  const result = applyDeltaV2(initial, delta());
  assert.equal(result.status, "applied");
  assert.equal(result.state.watermark.revision, 5);
  assert.ok("board" in result.state.view);
  assert.strictEqual(result.state.view.board, initial.view.board);
  assert.strictEqual(result.state.view.published, initial.view.published);
});

test("ignores duplicates without repeating preview and catalog effects", () => {
  const initial = playing();
  const result = applyDeltaV2(
    initial,
    delta({ seq: 5, revision: 4, closed_gesture_ids: [strokeId] }),
  );
  assert.deepEqual(result, { status: "duplicate", state: initial });
});

test("requests snapshots for foreign epochs and sequence gaps", () => {
  const initial = playing();
  assert.deepEqual(applyDeltaV2(initial, delta({ epoch: "another", seq: 1 })), {
    status: "snapshot_required",
    state: initial,
    reason: "epoch_changed",
  });
  assert.deepEqual(applyDeltaV2(initial, delta({ seq: 7 })), {
    status: "snapshot_required",
    state: initial,
    reason: "history_gap",
  });
});

test("rejects the whole patch on inconsistent metadata or object mutations", () => {
  const initial = playing();
  for (const overrides of [
    { revision: 3 },
    { revision: 6 },
    { set: { questions: [] }, unset: ["questions"] },
    { unset: ["private"] },
    { set: { deck_count: 0 }, board_remove: ["card:start-card"] },
    { board_upsert: [stroke(fragmentId, 5)], board_remove: [fragmentId] },
    { board_upsert: [stroke(fragmentId, 5), stroke(fragmentId, 5)] },
    { board_upsert: initial.view.board?.objects },
  ] satisfies Partial<DeltaV2>[]) {
    const result = applyDeltaV2(initial, delta(overrides));
    assert.deepEqual(result, {
      status: "snapshot_required",
      state: initial,
      reason: "invalid_delta",
    });
    assert.strictEqual(result.state, initial);
  }
});
