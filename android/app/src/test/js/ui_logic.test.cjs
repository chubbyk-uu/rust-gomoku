"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

const {
  boardDimensions,
  engineThinkingState,
  gameResult,
  setDialogOpen,
  syncBusyControls,
} = require("../../main/assets/ui_logic.js");

test("board sizing uses width in portrait and the limiting side in landscape", () => {
  assert.deepEqual(boardDimensions(390, 900, 390, 900, 12), {
    outerSize: 390,
    canvasSize: 378,
  });
  assert.deepEqual(boardDimensions(760, 430, 900, 460, 12), {
    outerSize: 430,
    canvasSize: 418,
  });
  assert.deepEqual(boardDimensions(8, 8, 390, 900, 12), {
    outerSize: 8,
    canvasSize: 0,
  });
});

function classList() {
  const classes = new Set();
  return {
    contains: (value) => classes.has(value),
    toggle(value, enabled) {
      if (enabled) classes.add(value);
      else classes.delete(value);
    },
  };
}

function element() {
  const attributes = new Map();
  return {
    classList: classList(),
    dataset: {},
    disabled: false,
    getAttribute: (name) => attributes.get(name),
    setAttribute: (name, value) => attributes.set(name, value),
  };
}

function fakeDocument() {
  const elements = {
    "btn-undo": element(),
    "btn-newgame": element(),
    "btn-start": element(),
    "more-difficulty": element(),
    "more-timelimit": element(),
    "opt-multithread": element(),
  };
  const options = [element(), element(), element(), element()];
  return {
    elements,
    options,
    getElementById: (id) => elements[id],
    querySelectorAll: (selector) => {
      assert.equal(
        selector,
        "#opt-gamemode button, #opt-side button, #opt-rule button, #opt-clockmode button, #opt-difficulty button, #opt-timelimit button",
      );
      return options;
    },
  };
}

test("engine thinking state disables play without mutating the settled state", () => {
  const settled = {
    can_play: false,
    engine_thinking: false,
    status: "你已落子，引擎思考中。",
    error: "old error",
    move_count: 9,
  };

  const thinking = engineThinkingState(settled);

  assert.notEqual(thinking, settled);
  assert.equal(thinking.can_play, false);
  assert.equal(thinking.engine_thinking, true);
  assert.equal(thinking.status, "引擎思考中...");
  assert.equal(thinking.error, null);
  assert.equal(settled.engine_thinking, false);
  assert.equal(settled.error, "old error");
});

test("busy and engine thinking disable every new-game control", () => {
  const document_ = fakeDocument();

  syncBusyControls(document_, true, {
    engine_thinking: false,
    can_undo: true,
  });
  assert.equal(document_.elements["btn-undo"].disabled, true);
  assert.equal(document_.elements["btn-newgame"].disabled, true);
  assert.equal(document_.elements["btn-start"].disabled, true);
  assert.equal(document_.elements["more-difficulty"].disabled, true);
  assert.equal(document_.elements["more-timelimit"].disabled, true);
  assert.equal(document_.elements["opt-multithread"].disabled, true);
  assert.ok(document_.options.every((button) => button.disabled));

  syncBusyControls(document_, false, {
    engine_thinking: false,
    can_undo: true,
  });
  assert.equal(document_.elements["btn-undo"].disabled, false);
  assert.equal(document_.elements["btn-newgame"].disabled, false);
  assert.equal(document_.elements["btn-start"].disabled, false);
  assert.equal(document_.elements["more-difficulty"].disabled, false);
  assert.equal(document_.elements["more-timelimit"].disabled, false);
  assert.equal(document_.elements["opt-multithread"].disabled, false);
  assert.ok(document_.options.every((button) => !button.disabled));

  syncBusyControls(document_, false, { engine_thinking: false, can_undo: false });
  assert.equal(document_.elements["btn-undo"].disabled, true);
});

test("syncBusyControls preserves modeLocked disabled buttons across refreshes", () => {
  const document_ = fakeDocument();
  document_.options[0].dataset.modeLocked = "true";
  document_.options[1].dataset.modeLocked = "false";

  syncBusyControls(document_, true, { engine_thinking: false, can_undo: true });
  assert.ok(document_.options.every((button) => button.disabled));

  syncBusyControls(document_, false, { engine_thinking: false, can_undo: true });
  assert.equal(document_.options[0].disabled, true);
  assert.equal(document_.options[1].disabled, false);
  assert.equal(document_.options[2].disabled, false);
});

test("opening and closing a dialog keeps its visibility and inert state synchronized", () => {
  const dialog = element();
  const backdrop = element();
  for (const open of [true, false]) {
    setDialogOpen(dialog, backdrop, open);
    assert.equal(dialog.classList.contains("open"), open);
    assert.equal(dialog.getAttribute("aria-hidden"), String(!open));
    assert.equal(dialog.inert, !open);
    assert.equal(backdrop.classList.contains("open"), open);
  }
});

test("game result distinguishes the human outcome", () => {
  assert.equal(gameResult({ winner: 0 }), null);
  assert.deepEqual(
    gameResult({ winner: 1, human_side: 1, move_count: 23 }),
    {
      key: "1:23",
      title: "你赢了",
      message: "第 23 手取胜。",
      tone: "win",
    },
  );
  assert.deepEqual(
    gameResult({ winner: -1, human_side: 1, move_count: 24 }),
    {
      key: "-1:24",
      title: "引擎获胜",
      message: "对局在第 24 手结束。",
      tone: "loss",
    },
  );
});

test("game result announces a draw", () => {
  assert.deepEqual(gameResult({ winner: 0, draw: true, move_count: 225 }), {
    key: "draw:225",
    title: "和棋",
    message: "棋盘在第 225 手填满，双方均未连成五子。",
    tone: "draw",
  });
});

test("game result announces the winning side in two-player mode", () => {
  assert.deepEqual(
    gameResult({ winner: 1, human_side: -1, move_count: 9, params: { mode: "two_player" } }),
    {
      key: "1:9",
      title: "黑方胜",
      message: "黑方在第 9 手取胜。",
      tone: "win",
    },
  );
  assert.deepEqual(
    gameResult({ winner: -1, human_side: 1, move_count: 12, params: { mode: "two_player" } }),
    {
      key: "-1:12",
      title: "白方胜",
      message: "白方在第 12 手取胜。",
      tone: "win",
    },
  );
});

test("the packaged page wires all tested UI helpers before app startup", () => {
  const repositoryRoot = path.resolve(__dirname, "../../../../..");
  const appScript = fs.readFileSync(
    path.join(repositoryRoot, "android/app/src/main/assets/app.js"),
    "utf8",
  );
  const page = fs.readFileSync(
    path.join(repositoryRoot, "android/app/src/main/assets/index.html"),
    "utf8",
  );

  assert.match(appScript, /UiLogic\.syncBusyControls\(document, busy, state\)/);
  assert.match(appScript, /UiLogic\.boardDimensions\(/);
  assert.match(appScript, /render\(UiLogic\.engineThinkingState\(state, tr\)\)/);
  assert.match(appScript, /UiLogic\.setDialogOpen\(dialog, backdrop, true\)/);
  assert.match(appScript, /UiLogic\.setDialogOpen\(dialog, backdrop, false\)/);
  for (const id of ["sheet-newgame", "sheet-more", "sheet-about", "result-dialog"]) {
    assert.match(page, new RegExp(`id="${id}"[^>]*aria-hidden="true" inert`));
  }
  assert.match(appScript, /UiLogic\.gameResult\(state, tr\)/);
  assert.match(appScript, /op: "set_difficulty", difficulty/);
  assert.match(appScript, /op: "set_time_limit", time_limit_ms/);
  assert.match(appScript, /op: "set_multithread", enabled/);
  assert.match(appScript, /setSegmentValue\("opt-difficulty", state\.params\.difficulty\)/);
  assert.match(appScript, /setSegmentValue\("opt-timelimit", String\(timeLimitMs\)\)/);
  assert.match(page, /id="opt-difficulty"/);
  assert.match(page, /id="opt-clockmode"/);
  assert.match(page, /id="opt-timelimit"/);
  assert.match(page, /id="more-difficulty"/);
  assert.match(page, /id="more-timelimit"/);
  assert.match(page, /id="opt-multithread"/);
  assert.match(page, /id="opt-gamemode"/);
  assert.match(page, /data-value="two_player"/);
  assert.match(page, /data-engine-only/);
  assert.match(page, /data-adv="eval"/);
  assert.match(page, /id="position-estimate"/);
  assert.match(page, /id="position-chart"/);
  assert.match(appScript, /renderNnueEstimate\(state\)/);
  assert.match(appScript, /NNUE \(Mix9svq · FastEngine\)/);
  assert.match(appScript, /op: "new_game", human_side, rule, mode, clock_mode/);
  assert.match(appScript, /mode === "two_player" && rawClockMode === "black_win"/);
  assert.match(appScript, /blackSideBtn\.dataset\.modeLocked = String\(blackWin\)/);
  assert.match(appScript, /renjuRuleBtn\.dataset\.modeLocked = String\(blackWin\)/);
  assert.match(page, /id="meta-difficulty"/);
  assert.match(appScript, /getElementById\("meta-difficulty"\)/);
  for (const difficulty of ["beginner", "normal", "senior", "master"]) {
    assert.match(page, new RegExp(`data-value="${difficulty}"`));
  }
  for (const limit of ["500", "1000", "2500", "5000"]) {
    assert.match(page, new RegExp(`data-value="${limit}"`));
  }
  assert.match(appScript, /tr\("休闲（固定深度）", "Casual \(fixed depth\)"\)/);
  assert.match(page, /id="ui-language"/);
  assert.match(page, /src="ui_language\.js"[\s\S]+src="ui_logic\.js"[\s\S]+src="app\.js"/);
});
