"use strict";

const launchParams = new URLSearchParams(location.search);
const systemTag = launchParams.get("lang") === "zh-CN" ? "zh-CN" : "en";
const { tag: uiTag, text: tr } = localizeUi(systemTag);

/* ===================================================================== *
 * Native transport: a promise wrapper over the @JavascriptInterface
 * bridge exposed by MainActivity (AndroidBridge.request(json, callbackId)).
 * Responses arrive on window.__onNativeResult(callbackId, responseJson).
 * ===================================================================== */
const pending = new Map();
const callPrefix = Date.now().toString(36) + "-" + Math.random().toString(36).slice(2);
let nextCallId = 0;

window.__onNativeResult = function (callbackId, responseJson) {
  const entry = pending.get(callbackId);
  if (!entry) return;
  pending.delete(callbackId);
  try {
    entry.resolve(JSON.parse(responseJson));
  } catch (err) {
    entry.reject(err);
  }
};

function nativeRequest(payload) {
  return new Promise((resolve, reject) => {
    if (!window.AndroidBridge || typeof window.AndroidBridge.request !== "function") {
      reject(new Error(tr("无法连接引擎", "Engine connection unavailable")));
      return;
    }
    const id = callPrefix + "-" + nextCallId++;
    pending.set(id, { resolve, reject });
    window.AndroidBridge.request(JSON.stringify({ ...payload, lang: uiTag }), id);
  });
}

/* ===================================================================== *
 * Constants and DOM references.
 * ===================================================================== */
const BLACK = 1, WHITE = -1, EMPTY = 0;
const GRID = 15;
const UiLogic = window.GomokuUiLogic;
const STARS = [[3, 3], [11, 3], [7, 7], [3, 11], [11, 11]];
const COLORS = {
  board: "#d9a85f", line: "#33291d", black: "#191714", white: "#f7f5ef",
  accent: "#176b55", danger: "#b3331f",
};

const canvas = document.getElementById("board");
const wrap = document.getElementById("board-wrap");
const area = document.getElementById("board-area");
const ctx = canvas.getContext("2d");
const positionPanel = document.getElementById("position-estimate");
const positionCurrent = document.getElementById("position-current");
const positionPoint = document.getElementById("position-point");
const positionChart = document.getElementById("position-chart");
const positionCtx = positionChart ? positionChart.getContext("2d") : null;
const chartBounds = { left: 56, right: 622, top: 14, bottom: 112 };
let selectedEstimatePly = null;
const statusMsg = document.getElementById("status-msg");
const turnDot = document.getElementById("turn-dot");
const toastEl = document.getElementById("toast");
const difficultyNames = {
  beginner: tr("入门", "Beginner"),
  normal: tr("普通", "Normal"),
  senior: tr("高级", "Advanced"),
  master: tr("大师", "Master"),
  custom: tr("自定义", "Custom"),
};

function formatTimeLimit(ms) {
  if (ms % 1000 === 0) return `${ms / 1000}s`;
  if (ms % 100 === 0) return `${(ms / 1000).toFixed(1)}s`;
  return `${ms}ms`;
}

let lastState = null;     // latest controller snapshot
let ghost = null;         // pending stone awaiting same-point confirmation: {x,y}
let busy = false;         // a native round-trip (incl. engine search) is running
const moveNumbersKey = "gomoku.showMoveNumbers";
let showNumbers = localStorage.getItem(moveNumbersKey) === "on";
let soundOn = true;       // play a click when a stone is placed
let prevMoveCount = null; // tracks placements to trigger the stone sound
let announcedResult = null;
let activeDialog = null;

// Board geometry, recomputed on resize (CSS-pixel logical space).
let size = 0, cell = 0, margin = 0;

/* ===================================================================== *
 * Geometry + rendering (devicePixelRatio aware).
 * ===================================================================== */
function resize() {
  const pad = 12; // #board-wrap padding (6px) * 2
  const dimensions = UiLogic.boardDimensions(
    area.clientWidth,
    area.clientHeight,
    window.innerWidth,
    window.innerHeight,
    pad,
  );
  const outerSize = dimensions.outerSize;
  size = dimensions.canvasSize;
  if (size <= 0) return;

  wrap.style.width = outerSize + "px";
  wrap.style.height = outerSize + "px";

  const dpr = window.devicePixelRatio || 1;
  canvas.style.width = size + "px";
  canvas.style.height = size + "px";
  canvas.width = Math.round(size * dpr);
  canvas.height = Math.round(size * dpr);
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0); // draw in CSS-pixel coordinates

  cell = size / 15.2;
  margin = cell * 0.6;
  draw();
}

function px(i) { return margin + i * cell; }

function stone(cx, cy, r, side) {
  ctx.beginPath();
  ctx.arc(cx, cy, r, 0, Math.PI * 2);
  ctx.fillStyle = side === BLACK ? COLORS.black : COLORS.white;
  ctx.fill();
  ctx.lineWidth = 1;
  ctx.strokeStyle = COLORS.line;
  ctx.stroke();
}

function draw() {
  if (size <= 0) return;
  ctx.clearRect(0, 0, size, size);
  ctx.fillStyle = COLORS.board;
  ctx.fillRect(0, 0, size, size);

  // grid
  ctx.strokeStyle = COLORS.line;
  ctx.lineWidth = Math.max(1, size / 480);
  for (let i = 0; i < GRID; i += 1) {
    const p = px(i);
    ctx.beginPath(); ctx.moveTo(px(0), p); ctx.lineTo(px(14), p); ctx.stroke();
    ctx.beginPath(); ctx.moveTo(p, px(0)); ctx.lineTo(p, px(14)); ctx.stroke();
  }
  // star points
  ctx.fillStyle = COLORS.line;
  for (const [x, y] of STARS) {
    ctx.beginPath(); ctx.arc(px(x), px(y), Math.max(2, cell * 0.08), 0, Math.PI * 2); ctx.fill();
  }

  const state = lastState;
  if (!state) return;

  // forbidden crosses (Renju, black to move only; controller-provided)
  ctx.strokeStyle = COLORS.danger;
  ctx.lineWidth = Math.max(2, cell * 0.07);
  for (const fp of state.forbidden_points || []) {
    const cx = px(fp.x), cy = px(fp.y), r = cell * 0.26;
    ctx.beginPath();
    ctx.moveTo(cx - r, cy - r); ctx.lineTo(cx + r, cy + r);
    ctx.moveTo(cx + r, cy - r); ctx.lineTo(cx - r, cy + r);
    ctx.stroke();
  }

  // stones
  const r = cell * 0.44;
  const cells = state.cells || [];
  for (let y = 0; y < GRID; y += 1) {
    for (let x = 0; x < GRID; x += 1) {
      const v = cells[y * GRID + x];
      if (v !== EMPTY) stone(px(x), px(y), r, v);
    }
  }

  // move numbers (optional) or last-move marker
  if (showNumbers) {
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.font = `${Math.round(cell * 0.42)}px system-ui, sans-serif`;
    for (const m of state.moves || []) {
      ctx.fillStyle = m.side === BLACK ? "#f3f1eb" : "#191714";
      ctx.fillText(String(m.number), px(m.x), px(m.y));
    }
  } else if (state.last_mark) {
    const [mx, my] = state.last_mark;
    ctx.beginPath();
    ctx.arc(px(mx), px(my), Math.max(3, cell * 0.12), 0, Math.PI * 2);
    ctx.fillStyle = COLORS.accent;
    ctx.fill();
  }

  // ghost (pending confirmation)
  if (ghost) {
    const side = state.side_to_move;
    ctx.globalAlpha = 0.45;
    stone(px(ghost.x), px(ghost.y), r, side);
    ctx.globalAlpha = 1;
    ctx.strokeStyle = COLORS.accent;
    ctx.lineWidth = Math.max(2, cell * 0.06);
    ctx.beginPath();
    ctx.arc(px(ghost.x), px(ghost.y), r + cell * 0.12, 0, Math.PI * 2);
    ctx.stroke();
  }
}

function locate(evt) {
  const rect = canvas.getBoundingClientRect();
  const lx = (evt.clientX - rect.left) * (size / rect.width);
  const ly = (evt.clientY - rect.top) * (size / rect.height);
  const x = Math.round((lx - margin) / cell);
  const y = Math.round((ly - margin) / cell);
  if (x < 0 || y < 0 || x >= GRID || y >= GRID) return null;
  // reject taps that land too far from any intersection (reduces mis-taps)
  if (Math.hypot(lx - px(x), ly - px(y)) > cell * 0.6) return null;
  return { x, y };
}

/* ===================================================================== *
 * UI helpers.
 * ===================================================================== */
let toastTimer = null;
function toast(text) {
  toastEl.textContent = text;
  toastEl.classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => toastEl.classList.remove("show"), 1800);
}
function haptic(ms) {
  try { if (navigator.vibrate) navigator.vibrate(ms); } catch (e) { /* unsupported */ }
}

function render(state) {
  lastState = state;
  // play a click when exactly one stone was added since the last render
  // (covers both the human's confirmed move and each engine reply, but not
  // undo, new game, ghost previews, or the optimistic thinking re-render)
  if (prevMoveCount !== null && state.move_count === prevMoveCount + 1) {
    if (soundOn) window.AndroidBridge?.playStoneSound?.();
  }
  prevMoveCount = state.move_count;
  // turn indicator
  turnDot.className = "";
  if (state.engine_thinking) {
    turnDot.classList.add("thinking");
  } else if (state.winner !== EMPTY || state.draw) {
    turnDot.classList.add("none");
  } else {
    turnDot.classList.add(state.side_to_move === WHITE ? "white" : "black");
  }
  // status text
  const msg = state.error || state.status || "";
  statusMsg.textContent = msg;
  statusMsg.classList.toggle("error", Boolean(state.error));
  document.getElementById("statusbar").classList.toggle("thinking", Boolean(state.engine_thinking) && !state.error);
  // title-bar meta
  const isRenju = state.params && state.params.rule === "renju";
  const ruleChip = document.getElementById("meta-rule");
  ruleChip.textContent = isRenju ? tr("有禁手", "Renju") : tr("无禁手", "Freestyle");
  ruleChip.classList.toggle("renju", isRenju);
  const twoPlayer = state.params.mode === "two_player";
  const sideChip = document.getElementById("meta-side");
  sideChip.textContent = twoPlayer ? tr("双人对弈", "Two Players") : (state.human_side === WHITE ? tr("你执白", "White (you)") : tr("你执黑", "Black (you)"));
  const isTimed = state.params.clock_mode === "timed";
  const isBlackWin = state.params.clock_mode === "black_win";
  const hasBook = Boolean(state.params.freestyle_book_available);
  const timeLimitMs = state.params.time_limit_ms || 1000;
  const difficultyChip = document.getElementById("meta-difficulty");
  difficultyChip.hidden = twoPlayer;
  difficultyChip.textContent = isBlackWin
    ? tr("AI 必胜", "AI Black-Win")
    : isTimed
    ? tr(`专业 ${formatTimeLimit(timeLimitMs)}`, `Pro ${formatTimeLimit(timeLimitMs)}`)
    : tr(`休闲·${difficultyNames[state.params.difficulty] || state.params.difficulty}`, `Casual · ${difficultyNames[state.params.difficulty] || state.params.difficulty}`);
  document.getElementById("meta-moves").textContent = tr(`第 ${state.move_count} 手`, `Move ${state.move_count}`);
  const blackWinBtn = document.getElementById("opt-clockmode-blackwin");
  if (blackWinBtn) {
    blackWinBtn.hidden = !hasBook;
    blackWinBtn.dataset.modeLocked = String(!hasBook);
    blackWinBtn.disabled = busy || Boolean(state && state.engine_thinking) || !hasBook;
  }
  setSegmentValue("opt-gamemode", state.params.mode);
  setSegmentValue("opt-clockmode", isBlackWin && hasBook ? "black_win" : (isTimed ? "timed" : "untimed"));
  setSegmentValue("opt-side", state.human_side === WHITE ? "white" : "black");
  setSegmentValue("opt-rule", state.params.rule);
  syncNewGameMode();
  if (state.params.difficulty !== "custom") {
    setSegmentValue("opt-difficulty", state.params.difficulty);
  }
  setSegmentValue("opt-timelimit", String(timeLimitMs));
  const moreDiffRow = document.getElementById("more-difficulty-row");
  const moreDiff = document.getElementById("more-difficulty");
  if (moreDiffRow && moreDiff) {
    moreDiffRow.hidden = twoPlayer || isTimed || isBlackWin;
    if (state.params.difficulty !== "custom") moreDiff.value = state.params.difficulty;
  }
  const moreTimeRow = document.getElementById("more-timelimit-row");
  const moreTime = document.getElementById("more-timelimit");
  if (moreTimeRow && moreTime) {
    moreTimeRow.hidden = twoPlayer || !isTimed;
    moreTime.value = String(timeLimitMs);
  }
  const mtRow = document.getElementById("row-multithread");
  const mtInput = document.getElementById("opt-multithread");
  const mtLabel = document.getElementById("multithread-label");
  if (mtRow && mtInput && mtLabel) {
    mtRow.hidden = twoPlayer || isBlackWin;
    const threads = state.params.threads || 1;
    mtInput.checked = threads > 1;
    mtLabel.textContent = threads > 1 ? tr(`多线程搜索（${threads} 线程）`, `Multithreading (${threads} threads)`) : tr("多线程搜索（单线程）", "Multithreading (off)");
  }
  // controls
  UiLogic.syncBusyControls(document, busy, state);
  // position estimate chart & advanced panel
  renderNnueEstimate(state);
  fillAdvanced(state.last_result, state.params);
  draw();
  showResultIfNeeded(state);
}

function blackExpectedScore(point) { return point.black_win + point.draw * 0.5; }
function percent(value) { return `${(value * 100).toFixed(1)}%`; }
function chartMaxPly(points) { return Math.max(4, points[points.length - 1].ply); }

function renderNnueEstimate(state) {
  if (!positionPanel || !positionChart || !positionCtx) return;
  const points = (state && state.nnue_history) || [];
  const p = (state && state.params) || {};
  const fallback = state && state.last_result && state.last_result.used_nnue === false;
  positionPanel.hidden = p.mode !== "vs_engine" || p.clock_mode !== "timed" || !p.nnue_available || fallback;
  positionChart.hidden = points.length === 0;
  if (positionPanel.hidden || points.length === 0) {
    selectedEstimatePly = null;
    if (positionCurrent) positionCurrent.textContent = tr("引擎落子后更新", "Updates after an engine move");
    if (positionPoint) positionPoint.textContent = "";
    return;
  }

  const latest = points[points.length - 1];
  const selected = points.find((point) => point.ply === selectedEstimatePly) || latest;
  const latestScore = blackExpectedScore(latest);
  const scorePerMille = Math.round(latestScore * 1000);
  const advantage = scorePerMille > 500 ? tr("黑方占优", "Black ahead") : scorePerMille < 500 ? tr("白方占优", "White ahead") : tr("均势", "Even");
  if (positionCurrent) {
    positionCurrent.textContent = tr(`第 ${latest.ply} 手 · ${advantage} ${percent(latestScore)}`, `Move ${latest.ply} · ${advantage} ${percent(latestScore)}`);
  }
  if (positionPoint) {
    positionPoint.textContent =
      tr(`第 ${selected.ply} 手：黑胜 ${percent(selected.black_win)} · 和棋 ${percent(selected.draw)} · 白胜 ${percent(selected.white_win)}`, `Move ${selected.ply} · Black ${percent(selected.black_win)} · Draw ${percent(selected.draw)} · White ${percent(selected.white_win)}`);
  }

  const { left, right, top, bottom } = chartBounds;
  const maxPly = chartMaxPly(points);
  const x = (ply) => left + (right - left) * ply / maxPly;
  const y = (score) => bottom - (bottom - top) * score;
  const c = positionCtx;
  c.clearRect(0, 0, positionChart.width, positionChart.height);
  c.font = '18px system-ui, "Noto Sans SC", sans-serif';
  c.fillStyle = "#6f685f";
  c.textAlign = "right";
  c.textBaseline = "middle";
  for (const score of [1, 0.5, 0]) {
    c.beginPath();
    c.strokeStyle = score === 0.5 ? "#9ea7a2" : "#e3e0d8";
    c.lineWidth = 1.5;
    c.setLineDash(score === 0.5 ? [6, 5] : []);
    c.moveTo(left, y(score));
    c.lineTo(right, y(score));
    c.stroke();
    c.fillText(`${score * 100}%`, left - 7, y(score));
  }
  c.setLineDash([]);
  c.fillText(tr(`${maxPly} 手`, `${maxPly} moves`), right, bottom + 19);
  c.textAlign = "left";
  c.fillText("0", left, bottom + 19);
  c.beginPath();
  c.strokeStyle = COLORS.accent;
  c.lineWidth = 3;
  points.forEach((point, index) => {
    const px_ = x(point.ply);
    const py_ = y(blackExpectedScore(point));
    if (index === 0) c.moveTo(px_, py_);
    else c.lineTo(px_, py_);
  });
  c.stroke();
  c.beginPath();
  c.fillStyle = COLORS.accent;
  c.arc(x(selected.ply), y(blackExpectedScore(selected)), 5.5, 0, Math.PI * 2);
  c.fill();
}

function selectEstimateAtEvent(evt) {
  const points = lastState && lastState.nnue_history;
  if (!points || !points.length || !positionChart) return;
  const rect = positionChart.getBoundingClientRect();
  if (rect.width <= 0) return;
  const x = (evt.clientX - rect.left) * positionChart.width / rect.width;
  const ply = (x - chartBounds.left) * chartMaxPly(points) / (chartBounds.right - chartBounds.left);
  selectedEstimatePly = points.reduce((best, point) =>
    Math.abs(point.ply - ply) < Math.abs(best.ply - ply) ? point : best).ply;
  renderNnueEstimate(lastState);
}

function fillAdvanced(res, params) {
  const set = (key, val) => {
    const el = document.querySelector(`[data-adv="${key}"]`);
    if (el) el.textContent = val;
  };
  const isTimed = params.clock_mode === "timed";
  const isBlackWin = params.clock_mode === "black_win";
  const limitLabel = formatTimeLimit(params.time_limit_ms || 1000);
  const usedNnue = res ? Boolean(res.used_nnue) : Boolean(params.use_nnue);
  set("eval", isBlackWin
    ? tr("无禁手必胜库 + VCF/VCT", "Freestyle Winning Book + VCF/VCT")
    : isTimed
    ? (usedNnue ? "NNUE (Mix9svq · FastEngine)" : tr("经典评估（未找到权重）", "Classical evaluation (weights missing)"))
    : tr("经典评估", "Classical evaluation"));
  set("clock", isBlackWin
    ? tr("AI 必胜（AI 执黑先手必胜）", "AI Black-Win (AI plays Black first)")
    : isTimed
    ? tr(`专业（每步 ${limitLabel}）`, `Pro (${limitLabel} per move)`)
    : tr("休闲（固定深度）", "Casual (fixed depth)"));
  set("difficulty", isBlackWin
    ? tr("AI 执黑先手必胜", "Proven AI Black Win")
    : isTimed
    ? tr("自动深度", "Automatic depth")
    : (difficultyNames[params.difficulty] || params.difficulty || "—"));
  set("threads", params.threads != null ? params.threads + tr(" 线程", " threads") : "—");
  if (!res) { set("score", "—"); set("depth", "—"); set("nodes", "—"); set("ms", "—"); return; }
  set("score", res.score);
  set("depth", res.depth);
  set("nodes", res.nodes != null ? res.nodes.toLocaleString(uiTag) : "—");
  set("ms", res.ms != null ? Math.round(res.ms) + " ms" : "—");
}

function setResultOpen(open) {
  if (open) {
    openDialog(
      document.getElementById("result-dialog"),
      document.getElementById("result-backdrop"),
      document.getElementById("btn-result-close"),
      document.getElementById("btn-newgame"),
    );
  } else {
    closeDialog(document.getElementById("result-dialog"));
  }
}

function showResultIfNeeded(state) {
  const result = UiLogic.gameResult(state, tr);
  if (!result) {
    announcedResult = null;
    setResultOpen(false);
    return;
  }
  if (announcedResult === result.key) return;
  announcedResult = result.key;
  document.getElementById("result-title").textContent = result.title;
  document.getElementById("result-message").textContent = result.message;
  document.getElementById("result-mark").className = result.tone;
  setResultOpen(true);
}

/* ===================================================================== *
 * Game flow.
 * ===================================================================== */
async function applyAndContinue(response) {
  if (!response.ok) {
    throw new Error(response.error?.message || tr("请求失败", "Request failed"));
  }
  let state = response.state;
  render(state);
  // In two-player mode the engine never moves; humans alternate on both sides.
  while (state.params.mode !== "two_player" && state.winner === EMPTY && !state.draw && state.side_to_move !== state.human_side) {
    const settledState = state;
    render(UiLogic.engineThinkingState(state, tr));
    try {
      const moved = await nativeRequest({ op: "engine_move" });
      if (!moved.ok) {
        throw new Error(moved.error?.message || tr("引擎落子失败", "The engine could not play a move"));
      }
      state = moved.state;
    } catch (err) {
      render(settledState);
      throw err;
    }
    render(state);
    if (state.error) break;
  }
}

async function guarded(fn) {
  if (busy) {
    toast(tr("引擎思考中，请稍候", "The engine is thinking. Please wait."));
    return false;
  }
  busy = true;
  if (lastState) render(lastState);
  let errorMessage;
  try {
    await fn();
  } catch (err) {
    errorMessage = err?.message || String(err);
  } finally {
    busy = false;
    if (lastState) render(lastState);
  }
  if (errorMessage) {
    statusMsg.textContent = errorMessage;
    statusMsg.classList.add("error");
  }
  return true;
}

function isForbidden(x, y) {
  return (lastState.forbidden_points || []).some((p) => p.x === x && p.y === y);
}

// Tap-preview + tap-same-point-to-confirm placement.
function onBoardTap(evt) {
  if (busy || !lastState || !lastState.can_play) return;
  const cell_ = locate(evt);
  if (!cell_) return;
  const { x, y } = cell_;

  if (lastState.cells[y * GRID + x] !== EMPTY) return; // occupied

  if (isForbidden(x, y)) {
    haptic(20);
    toast(tr("黑棋禁手，不能落在这里", "Forbidden for Black. Choose another point."));
    return;
  }

  if (ghost && ghost.x === x && ghost.y === y) {
    ghost = null; // confirm
    guarded(async () => {
      const played = await nativeRequest({ op: "play", x, y });
      await applyAndContinue(played);
    });
  } else {
    ghost = { x, y }; // preview / move preview
    haptic(8);
    statusMsg.textContent = tr("再次点击该点落子", "Tap again to place the stone");
    statusMsg.classList.remove("error");
    draw();
  }
}

/* ===================================================================== *
 * Dialogs.
 * ===================================================================== */
function openDialog(dialog, backdrop, initialFocus, returnFocus) {
  if (activeDialog?.dialog === dialog) return;
  if (activeDialog) closeDialog(activeDialog.dialog);
  activeDialog = { dialog, backdrop, returnFocus };
  UiLogic.setDialogOpen(dialog, backdrop, true);
  initialFocus.focus();
  document.getElementById("app").inert = true;
}

function closeDialog(dialog) {
  if (activeDialog?.dialog !== dialog) return;
  const { backdrop, returnFocus } = activeDialog;
  activeDialog = null;
  document.getElementById("app").inert = false;
  (returnFocus.disabled ? document.getElementById("btn-more") : returnFocus).focus();
  UiLogic.setDialogOpen(dialog, backdrop, false);
}

function openSheet(name) {
  const dialog = document.getElementById("sheet-" + name);
  openDialog(
    dialog,
    document.querySelector(`.sheet-backdrop[data-backdrop="${name}"]`),
    dialog.querySelector(name === "more" ? "#opt-numbers" : "[data-close]"),
    document.getElementById(name === "newgame" ? "btn-newgame" : "btn-more"),
  );
}
function closeSheet(name) {
  closeDialog(document.getElementById("sheet-" + name));
}

function bindAboutSheet() {
  const version = launchParams.get("version");
  if (/^\d+\.\d+\.\d+$/.test(version)) {
    const label = document.getElementById("about-version");
    label.textContent = tr(`版本 ${version}`, `Version ${version}`);
    label.hidden = false;
    document.getElementById("about-source").href += `/tree/v${version}`;
  }
  document.getElementById("btn-about").addEventListener("click", () => {
    closeSheet("more");
    openSheet("about");
  });
  for (const details of document.querySelectorAll("#sheet-about [data-license]")) {
    const content = details.querySelector("pre");
    details.addEventListener("toggle", async () => {
      if (!details.open || content.dataset.loaded) return;
      try {
        const response = await fetch(`legal/${details.dataset.license}`);
        if (!response.ok) throw new Error(response.status);
        content.textContent = await response.text();
        content.dataset.loaded = "true";
      } catch {
        content.textContent = tr("无法读取许可文件。", "Could not load the license.");
      }
    });
  }
}

function segValue(groupId) {
  return document.querySelector(`#${groupId} button[aria-pressed="true"]`).dataset.value;
}
function setSegmentValue(groupId, value) {
  for (const button of document.querySelectorAll(`#${groupId} button`)) {
    button.setAttribute("aria-pressed", String(button.dataset.value === value));
  }
}
function bindSegmented(groupId) {
  const group = document.getElementById(groupId);
  group.addEventListener("click", (e) => {
    const btn = e.target.closest("button");
    if (!btn || btn.disabled) return;
    for (const b of group.querySelectorAll("button")) {
      b.setAttribute("aria-pressed", String(b === btn));
    }
  });
}

// Engine-only new-game rows (执棋 / 模式 / 难度 / 限时) are irrelevant in two-player mode,
// and Black-Win mode locks Freestyle + AI plays Black (human plays White).
function syncNewGameMode() {
  const twoPlayer = segValue("opt-gamemode") === "two_player";
  const clockMode = segValue("opt-clockmode");
  const timed = clockMode === "timed";
  const blackWin = !twoPlayer && clockMode === "black_win";
  const locked = busy || Boolean(lastState && lastState.engine_thinking);
  const hasBook = Boolean(lastState && lastState.params && lastState.params.freestyle_book_available);
  for (const row of document.querySelectorAll("[data-engine-only]")) {
    row.hidden = twoPlayer;
  }
  const blackSideBtn = document.querySelector('#opt-side button[data-value="black"]');
  const renjuRuleBtn = document.querySelector('#opt-rule button[data-value="renju"]');
  const blackWinBtn = document.getElementById("opt-clockmode-blackwin");
  if (blackWin) {
    setSegmentValue("opt-side", "white");
    setSegmentValue("opt-rule", "freestyle");
  }
  if (blackSideBtn) {
    blackSideBtn.dataset.modeLocked = String(blackWin);
    blackSideBtn.disabled = locked || blackWin;
  }
  if (renjuRuleBtn) {
    renjuRuleBtn.dataset.modeLocked = String(blackWin);
    renjuRuleBtn.disabled = locked || blackWin;
  }
  if (blackWinBtn) {
    blackWinBtn.hidden = !hasBook;
    blackWinBtn.dataset.modeLocked = String(!hasBook);
    blackWinBtn.disabled = locked || !hasBook;
  }
  const diffRow = document.getElementById("newgame-difficulty-row");
  const timeRow = document.getElementById("newgame-timelimit-row");
  const blackWinHint = document.getElementById("newgame-blackwin-hint");
  if (diffRow) diffRow.hidden = twoPlayer || timed || blackWin;
  if (timeRow) timeRow.hidden = twoPlayer || !timed;
  if (blackWinHint) blackWinHint.hidden = !blackWin;
}

/* ===================================================================== *
 * Wiring.
 * ===================================================================== */
function bindEvents() {
  canvas.addEventListener("click", onBoardTap);

  document.getElementById("btn-undo").addEventListener("click", () => guarded(async () => {
    if (!lastState?.can_undo) return;
    ghost = null;
    await applyAndContinue(await nativeRequest({ op: "undo" }));
  }));

  document.getElementById("btn-newgame").addEventListener("click", () => {
    if (busy || (lastState && lastState.engine_thinking)) {
      toast(tr("引擎思考中，请稍候", "The engine is thinking. Please wait."));
      return;
    }
    openSheet("newgame");
  });
  document.getElementById("btn-more").addEventListener("click", () => openSheet("more"));
  document.getElementById("btn-result-close").addEventListener("click", () => {
    setResultOpen(false);
  });
  document.getElementById("btn-result-newgame").addEventListener("click", () => {
    setResultOpen(false);
    openSheet("newgame");
  });

  for (const el of document.querySelectorAll("[data-close]")) {
    el.addEventListener("click", () => closeSheet(el.dataset.close));
  }
  for (const el of document.querySelectorAll(".sheet-backdrop")) {
    el.addEventListener("click", () => closeSheet(el.dataset.backdrop));
  }
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && activeDialog) {
      event.preventDefault();
      closeDialog(activeDialog.dialog);
    }
  });

  bindSegmented("opt-gamemode");
  document.getElementById("opt-gamemode").addEventListener("click", (e) => {
    if (e.target.closest("button")) syncNewGameMode();
  });
  bindSegmented("opt-side");
  bindSegmented("opt-rule");
  bindSegmented("opt-clockmode");
  document.getElementById("opt-clockmode").addEventListener("click", (e) => {
    if (e.target.closest("button")) syncNewGameMode();
  });
  bindSegmented("opt-difficulty");
  bindSegmented("opt-timelimit");

  document.getElementById("btn-start").addEventListener("click", () => {
    if (busy || (lastState && lastState.engine_thinking)) {
      toast(tr("引擎思考中，请稍候", "The engine is thinking. Please wait."));
      return;
    }
    const mode = segValue("opt-gamemode");
    const human_side = segValue("opt-side");
    const rule = segValue("opt-rule");
    const rawClockMode = segValue("opt-clockmode");
    const clock_mode = (mode === "two_player" && rawClockMode === "black_win") ? "timed" : rawClockMode;
    const difficulty = segValue("opt-difficulty");
    const time_limit_ms = Number(segValue("opt-timelimit")) || 1000;
    closeSheet("newgame");
    guarded(async () => {
      ghost = null;
      // Engine settings only matter when the engine plays Casual or Pro.
      if (mode !== "two_player" && clock_mode !== "black_win") {
        if (clock_mode === "timed") {
          await nativeRequest({ op: "set_time_limit", time_limit_ms });
        } else {
          await nativeRequest({ op: "set_difficulty", difficulty });
        }
      }
      await applyAndContinue(await nativeRequest({ op: "new_game", human_side, rule, mode, clock_mode }));
    });
  });

  const moreDiff = document.getElementById("more-difficulty");
  if (moreDiff) {
    moreDiff.addEventListener("change", () => {
      const difficulty = moreDiff.value;
      guarded(async () => {
        const res = await nativeRequest({ op: "set_difficulty", difficulty });
        if (!res.ok) {
          toast((res.error && res.error.message) || tr("切换难度失败", "Could not change difficulty"));
          if (lastState) render(lastState);
          return;
        }
        render(res.state);
      });
    });
  }

  const moreTime = document.getElementById("more-timelimit");
  if (moreTime) {
    moreTime.addEventListener("change", () => {
      const time_limit_ms = Number(moreTime.value);
      guarded(async () => {
        const res = await nativeRequest({ op: "set_time_limit", time_limit_ms });
        if (!res.ok) {
          toast((res.error && res.error.message) || tr("切换限时失败", "Could not change time limit"));
          if (lastState) render(lastState);
          return;
        }
        render(res.state);
      });
    });
  }

  const numBtn = document.getElementById("opt-numbers");
  function renderMoveNumbersButton() {
    numBtn.setAttribute("aria-pressed", String(showNumbers));
    numBtn.textContent = showNumbers ? tr("开", "On") : tr("关", "Off");
  }
  renderMoveNumbersButton();
  numBtn.addEventListener("click", () => {
    showNumbers = !showNumbers;
    localStorage.setItem(moveNumbersKey, showNumbers ? "on" : "off");
    renderMoveNumbersButton();
    draw();
  });

  bindAudioToggle("move-sound", tr, enabled => { soundOn = enabled; });
  bindAudioToggle("background-music", tr, enabled => {
    window.AndroidBridge?.setBackgroundMusic?.(enabled);
  });

  const mtInput = document.getElementById("opt-multithread");
  if (mtInput) {
    mtInput.addEventListener("change", () => {
      const enabled = mtInput.checked;
      guarded(async () => {
        const res = await nativeRequest({ op: "set_multithread", enabled });
        if (!res.ok) {
          toast((res.error && res.error.message) || tr("切换线程失败", "Could not change thread count"));
          if (lastState) render(lastState);
          return;
        }
        render(res.state);
      });
    });
  }

  if (positionChart) {
    positionChart.addEventListener("pointerdown", selectEstimateAtEvent);
    positionChart.addEventListener("pointermove", (evt) => {
      if (evt.buttons || evt.pointerType === "mouse") selectEstimateAtEvent(evt);
    });
    const resetEstimateSelection = () => {
      selectedEstimatePly = null;
      if (lastState) renderNnueEstimate(lastState);
    };
    positionChart.addEventListener("pointerleave", resetEstimateSelection);
    positionChart.addEventListener("pointercancel", resetEstimateSelection);
  }

  window.addEventListener("resize", resize);
  window.addEventListener("orientationchange", resize);
}

/* ===================================================================== *
 * Boot. Re-runs after rotation recreates the page; the native handle and
 * any in-flight search live in the ViewModel, so state() re-syncs the board.
 * ===================================================================== */
bindEvents();
bindAboutSheet();
resize();
guarded(async () => {
  await applyAndContinue(await nativeRequest({ op: "state" }));
});
