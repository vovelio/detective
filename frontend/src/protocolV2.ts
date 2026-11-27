import type {
  BoardObject,
  GameSnapshot,
  Phase,
  RoomInfo,
} from "./contracts.ts";

type StrokeObject = Extract<BoardObject, { kind: "stroke" }>;
export type BoardObjectV2 =
  | Exclude<BoardObject, StrokeObject>
  | (StrokeObject & {
      payload: {
        author_id: string | null;
        color: string;
        width: 3;
        revision: number | null;
      };
    });
export type GameSnapshotV2 = Omit<GameSnapshot, "board"> & {
  board?: { objects: BoardObjectV2[] };
};
export type SnapshotV2 = RoomInfo | GameSnapshotV2;

export interface WatermarkV2 {
  epoch: string;
  seq: number;
  revision: number;
}

export interface AppliedSnapshotV2 {
  watermark: WatermarkV2;
  view: SnapshotV2;
}

type LobbyFields = Omit<RoomInfo, "revision">;
type GameFields = Omit<GameSnapshotV2, "revision" | "board" | "phase"> & {
  phase: Phase;
};
type DeltaFields = Partial<LobbyFields & GameFields>;

export interface DeltaV2 extends WatermarkV2 {
  protocol_version: 2;
  type: "delta";
  set: DeltaFields;
  unset: (keyof DeltaFields)[];
  board_upsert: BoardObjectV2[];
  board_remove: string[];
  closed_gesture_ids: string[];
  catalog_invalidated: boolean;
}

export type DeltaResultV2 =
  | {
      status: "applied";
      state: AppliedSnapshotV2;
      closedGestureIds: readonly string[];
      catalogInvalidated: boolean;
    }
  | { status: "duplicate"; state: AppliedSnapshotV2 }
  | {
      status: "snapshot_required";
      state: AppliedSnapshotV2;
      reason: "epoch_changed" | "history_gap" | "invalid_delta";
    };

const lobbyFields = [
  "code",
  "member_id",
  "host_id",
  "selected_case_id",
  "phase",
  "players",
] as const satisfies ReadonlyArray<keyof LobbyFields>;

const requiredGameFields = [
  "game_id",
  "host_id",
  "players",
  "active_player_id",
  "turn_order",
  "deck_count",
  "discarded_count",
  "case",
  "intro",
  "published",
  "finish_proposed_by",
  "answers",
  "assets",
  "private",
  "phase",
] as const satisfies ReadonlyArray<keyof GameFields>;

const gameFields = [
  ...requiredGameFields,
  "questions",
  "answer_key",
  "cards",
  "discarded",
  "solution",
  "result",
] as const satisfies ReadonlyArray<keyof GameFields>;

const patchFields = new Set<string>([...lobbyFields, ...gameFields]);
const phases = new Set<Phase>([
  "LOBBY",
  "INTRO",
  "PLAYING",
  "DISCUSSION",
  "ANSWERING",
  "REVIEW",
  "RESULTS",
  "FINISHED",
]);

function integer(value: number): boolean {
  return Number.isInteger(value) && value >= 0 && value <= 2147483647;
}

function applyBoard(
  view: GameSnapshotV2,
  delta: DeltaV2,
): GameSnapshotV2 | null {
  const changed =
    delta.board_upsert.length > 0 || delta.board_remove.length > 0;
  if (!changed && !Object.hasOwn(delta.set, "published")) return view;

  const objects = new Map(
    view.board?.objects.map((object) => [object.id, object]),
  );
  const touched = new Set<string>();

  for (const object of delta.board_upsert) {
    const previous = objects.get(object.id);
    if (
      touched.has(object.id) ||
      !integer(object.version) ||
      (previous &&
        (object.kind !== previous.kind || object.version <= previous.version))
    ) {
      return null;
    }
    touched.add(object.id);
    objects.set(object.id, object);
  }
  for (const id of delta.board_remove) {
    if (touched.has(id) || id.startsWith("card:") || !objects.delete(id))
      return null;
    touched.add(id);
  }

  const publishedIds = new Set(view.published.map(({ card }) => card.id));
  for (const object of objects.values()) {
    if (
      object.kind === "card_position" &&
      (object.id !== `card:${object.payload.card_id}` ||
        !publishedIds.has(object.payload.card_id))
    ) {
      return null;
    }
  }

  let positionChanged = false;
  const published = view.published.map((item) => {
    const object = objects.get(`card:${item.card.id}`);
    if (!object || object.kind !== "card_position") return item;
    const { x, y } = object.payload;
    if (item.position.x === x && item.position.y === y) return item;
    positionChanged = true;
    return { ...item, position: { x, y } };
  });
  return {
    ...view,
    published: positionChanged ? published : view.published,
    ...(changed ? { board: { objects: [...objects.values()] } } : {}),
  };
}

/**
 * Applies a decoded server delta. The transport validates wire shapes before
 * calling this function. Cross-frame and cross-field rules are checked here.
 */
export function applyDeltaV2(
  state: AppliedSnapshotV2,
  delta: DeltaV2,
): DeltaResultV2 {
  const recover = (
    reason: Extract<DeltaResultV2, { status: "snapshot_required" }>["reason"],
  ): DeltaResultV2 => ({ status: "snapshot_required", state, reason });

  if (delta.epoch !== state.watermark.epoch) return recover("epoch_changed");
  if (
    delta.protocol_version !== 2 ||
    delta.type !== "delta" ||
    !integer(delta.seq) ||
    !integer(delta.revision)
  ) {
    return recover("invalid_delta");
  }
  if (delta.seq <= state.watermark.seq) return { status: "duplicate", state };
  if (delta.seq !== state.watermark.seq + 1) return recover("history_gap");

  const setKeys = Object.keys(delta.set);
  if (
    delta.revision < state.watermark.revision ||
    delta.revision > state.watermark.revision + 1 ||
    [...setKeys, ...delta.unset].some((key) => !patchFields.has(key)) ||
    new Set(delta.unset).size !== delta.unset.length ||
    delta.unset.some((key) => Object.hasOwn(delta.set, key))
  ) {
    return recover("invalid_delta");
  }

  const viewFields: Record<string, unknown> = { ...state.view, ...delta.set };
  for (const key of delta.unset) delete viewFields[key];
  viewFields.revision = delta.revision;
  const phase = viewFields.phase as Phase;
  if (!phases.has(phase)) return recover("invalid_delta");

  const requiredFields = phase === "LOBBY" ? lobbyFields : requiredGameFields;
  if (requiredFields.some((key) => viewFields[key] === undefined))
    return recover("invalid_delta");

  if (phase === "LOBBY") {
    if (
      state.view.phase !== "LOBBY" ||
      delta.revision !== 0 ||
      delta.board_upsert.length ||
      delta.board_remove.length ||
      delta.closed_gesture_ids.length ||
      Object.keys(viewFields).some(
        (key) =>
          key !== "revision" && !lobbyFields.some((field) => field === key),
      )
    ) {
      return recover("invalid_delta");
    }
  } else if (
    delta.revision !== state.watermark.revision + 1 ||
    delta.catalog_invalidated ||
    Object.keys(viewFields).some(
      (key) =>
        key !== "revision" &&
        key !== "board" &&
        !gameFields.some((field) => field === key),
    )
  ) {
    return recover("invalid_delta");
  }

  const patched = viewFields as unknown as SnapshotV2;
  const view = "game_id" in patched ? applyBoard(patched, delta) : patched;
  if (!view) return recover("invalid_delta");
  return {
    status: "applied",
    state: {
      watermark: {
        epoch: delta.epoch,
        seq: delta.seq,
        revision: delta.revision,
      },
      view,
    },
    closedGestureIds: delta.closed_gesture_ids,
    catalogInvalidated: delta.catalog_invalidated,
  };
}
