//! NNUE-Policy-guided Depth-First Proof-Number (DFPN) solver for 15x15
//! Freestyle Black-first-win, with full-board completeness sealing at every
//! proven White AND node, compact `WinningBook` extraction, and an independent
//! full-board mathematical `Verifier`.

use std::time::{Duration, Instant};

use crate::constants::{BLACK, BOARD_AREA, BOARD_SIZE, WHITE};
use crate::fast_engine::board::{step_pos, Bitboard225, FastBoard, NONE_MOVE};
use crate::fast_engine::movegen::find_p4_pos;
use crate::fast_engine::pattern::{Pattern4, FE_BLACK, FE_WHITE};
use crate::freestyle_solver::symmetry::{
    format_coord, inverse_transform_pos, transform_pos, FastBuildHasher, FastHashMap, FastHashSet,
    SymHashTracker,
};
use crate::freestyle_solver::vct::{
    generate_complete_flex4_defences, mark_line_neighborhood, or_bitboard, VctConfig, VctOutcome,
    VctSolver,
};
use crate::freestyle_solver::WinningBook;
use crate::nnue::Mix9svqEvaluator;
use crate::rules::RuleSet;

/// Proof/disproof infinity (small enough that sums of <= 225 children never overflow u32).
const INF: u32 = 1_000_000_000;

#[inline(always)]
fn sat_add(a: u32, b: u32) -> u32 {
    a.saturating_add(b).min(INF)
}

#[derive(Clone, Copy, Debug)]
struct DfpnEntry {
    pn: u32,
    dn: u32,
    /// Best Black move in canonical coordinates (`255` = unset / leaf VCT).
    best_move: u8,
    /// Whether this node was proven directly via immediate win or leaf VCT.
    #[allow(dead_code)]
    proven_by_vct: bool,
}

impl Default for DfpnEntry {
    fn default() -> Self {
        Self {
            pn: 1,
            dn: 1,
            best_move: 255,
            proven_by_vct: false,
        }
    }
}

/// Configuration for the Freestyle DFPN prover.
#[derive(Clone, Copy, Debug)]
pub struct DfpnConfig {
    /// VCT budget used for fast leaf proving and Pass-VCT defence screening.
    pub leaf_vct: VctConfig,
    /// Deeper VCT budget used during completeness sealing to avoid unnecessary
    /// DFPN branching on obviously losing far-away White moves.
    pub seal_vct: VctConfig,
    /// Maximum number of Black candidate moves considered at each OR node
    /// (ordered by NNUE policy + tactical priority).
    pub black_width: usize,
    /// Optional forced first Black move at root (`ply == 0`) to focus 100% of
    /// proof effort on a known strongest opening line (e.g. Huayue / Puyue).
    pub force_root_move: Option<usize>,
    /// Maximum ply depth from the starting position for DFPN (beyond this, only
    /// VCT wins are accepted).
    pub max_ply: usize,
    /// Hard DFPN node limit (`0` = unlimited).
    pub max_nodes: u64,
    /// Optional wall-clock time limit (`None` = unlimited).
    pub time_limit: Option<Duration>,
    /// Maximum entries in DFPN TT before pruning unproven entries.
    pub max_tt_entries: usize,
    /// Print periodic progress every `progress_interval_nodes` nodes (`0` = quiet).
    pub progress_interval_nodes: u64,
}

impl Default for DfpnConfig {
    fn default() -> Self {
        Self {
            leaf_vct: VctConfig {
                max_threats: 5,
                max_attack_moves: 18,
                node_limit: 12_000,
            },
            seal_vct: VctConfig {
                max_threats: 5,
                max_attack_moves: 18,
                node_limit: 40_000,
            },
            black_width: 6,
            force_root_move: None,
            max_ply: 24,
            max_nodes: 500_000,
            time_limit: None,
            max_tt_entries: 4_000_000,
            progress_interval_nodes: 2_000,
        }
    }
}

// FastBoard tracks threats on empty cells, not wins already on the board.
// Check imported positions once, outside the recursive solver and verifier.
fn check_start(board: &FastBoard) -> Result<(), String> {
    if board.rule() != RuleSet::Freestyle {
        return Err("expected Freestyle rules".into());
    }
    if board.moves_left() == 0 {
        return Err("game over: full board".into());
    }
    for pos in 0..BOARD_AREA {
        if board.is_empty(pos) {
            continue;
        }
        let stone = board.cell_bits(pos);
        if (0..4).any(|dir| {
            (1..=4).all(|step| {
                step_pos(pos, dir, step).is_some_and(|next| board.cell_bits(next) == stone)
            })
        }) {
            return Err("game over: five already on board".into());
        }
    }
    Ok(())
}

/// Outcome of a DFPN proof attempt. If neither flag is set the result is unknown.
#[derive(Clone, Debug, Default)]
pub struct DfpnResult {
    pub invalid_position: Option<String>,
    pub proven: bool,
    pub disproven: bool,
    pub aborted: bool,
    pub best_move: Option<usize>,
    pub dfpn_nodes: u64,
    pub vct_calls: u64,
    pub vct_wins: u64,
    pub seal_checks: u64,
    pub seal_rescues: u64,
    pub tt_entries: usize,
    pub elapsed: Duration,
}

/// NNUE-Policy-guided Freestyle DFPN prover.
pub struct FreestyleDfpnSolver<'a> {
    cfg: DfpnConfig,
    evaluator: Option<&'a mut Mix9svqEvaluator>,
    vct: VctSolver,
    tt: FastHashMap<u128, DfpnEntry>,
    /// Cached extra White defences discovered during completeness sealing for an AND node.
    extra_defences: FastHashMap<u128, Vec<u8>>,
    /// Cached initial Pass-VCT / candidate defences for an AND node (in canonical coords).
    and_cands: FastHashMap<u128, Vec<u8>>,
    /// Cached ordered Black candidates for an OR node (in canonical coords).
    or_cands: FastHashMap<u128, Vec<u8>>,
    dfpn_nodes: u64,
    vct_calls: u64,
    vct_wins: u64,
    seal_checks: u64,
    seal_rescues: u64,
    start_time: Instant,
    aborted: bool,
    incomplete: bool,
}

impl<'a> FreestyleDfpnSolver<'a> {
    pub fn new(cfg: DfpnConfig, evaluator: Option<&'a mut Mix9svqEvaluator>) -> Self {
        Self {
            cfg,
            evaluator,
            vct: VctSolver::new(1 << 20),
            tt: FastHashMap::with_capacity_and_hasher(1 << 16, FastBuildHasher::default()),
            extra_defences: FastHashMap::default(),
            and_cands: FastHashMap::default(),
            or_cands: FastHashMap::default(),
            dfpn_nodes: 0,
            vct_calls: 0,
            vct_wins: 0,
            seal_checks: 0,
            seal_rescues: 0,
            start_time: Instant::now(),
            aborted: false,
            incomplete: false,
        }
    }

    pub fn tt_len(&self) -> usize {
        self.tt.len()
    }

    fn check_root(&self, board: &FastBoard, side: usize) -> Result<(), String> {
        check_start(board)?;
        if board.side_to_move() != side {
            return Err("wrong side to move for this proof".into());
        }
        if self
            .cfg
            .force_root_move
            .is_some_and(|mv| mv >= BOARD_AREA || !board.is_empty(mv))
        {
            return Err("invalid or occupied forced move".into());
        }
        Ok(())
    }

    fn counted_vct(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        cfg: VctConfig,
        collect: bool,
    ) -> VctOutcome {
        let out = self.vct.solve_vct_with_sym(board, sym, cfg, collect);
        self.vct_calls += 1;
        self.vct_wins += u64::from(out.winning_move.is_some());
        out
    }

    fn reset_attempt(&mut self) {
        // Restricted roots and horizon cutoffs are local to one attempt.
        self.tt.clear();
        self.or_cands.clear();
        self.and_cands.clear();
        self.extra_defences.clear();
        self.incomplete = false;
        self.start_time = Instant::now();
        self.dfpn_nodes = 0;
        self.vct_calls = 0;
        self.vct_wins = 0;
        self.seal_checks = 0;
        self.seal_rescues = 0;
        self.aborted = false;
    }

    /// Attempt to prove that Black (`FE_BLACK`) has a 100% forced win from `board`.
    /// `board.side_to_move()` must be `FE_BLACK`.
    pub fn prove(&mut self, board: &mut FastBoard) -> DfpnResult {
        self.reset_attempt();
        if let Err(reason) = self.check_root(board, FE_BLACK) {
            return DfpnResult {
                invalid_position: Some(reason),
                ..Default::default()
            };
        }
        if let Some(ev) = self.evaluator.as_deref_mut() {
            sync_evaluator_from_fast_board(ev, board);
        }

        let mut sym = SymHashTracker::from_board(board);
        self.mid(board, &mut sym, INF - 1, INF - 1, 0);

        let (root_key, root_sym) = sym.canonical();
        let entry = self.tt.get(&root_key).copied().unwrap_or_default();
        let proven = entry.pn == 0 && entry.dn == INF;
        // Internal dn=0 also prunes bounded failures. Only publish a negative
        // result if the attempt used no speculative exclusions or horizon cuts.
        let disproven = !self.incomplete && !self.aborted && entry.pn == INF && entry.dn == 0;
        let best_move = if proven && (entry.best_move as usize) < BOARD_AREA {
            Some(inverse_transform_pos(entry.best_move as usize, root_sym))
        } else {
            None
        };

        DfpnResult {
            invalid_position: None,
            proven,
            disproven,
            aborted: self.aborted,
            best_move,
            dfpn_nodes: self.dfpn_nodes,
            vct_calls: self.vct_calls,
            vct_wins: self.vct_wins,
            seal_checks: self.seal_checks,
            seal_rescues: self.seal_rescues,
            tt_entries: self.tt.len(),
            elapsed: self.start_time.elapsed(),
        }
    }

    /// Extract a minimal `WinningBook` from a proven root position.
    ///
    /// Only stores Black moves at positions that are NOT immediately solved by
    /// `book_vct` (so the resulting book is tiny while remaining 100% verifiable).
    pub fn extract_winning_book(
        &mut self,
        board: &mut FastBoard,
        book_vct: VctConfig,
    ) -> Result<WinningBook, String> {
        self.check_root(board, FE_BLACK)?;
        let mut book = WinningBook::new(book_vct.max_threats as u16);
        let mut sym = SymHashTracker::from_board(board);
        let mut visited_black = FastHashSet::default();
        let mut vct_checker = VctSolver::new(1 << 20);
        let mut cold_vct = VctSolver::new(1 << 14);

        // A constrained proof must materialize the requested move even if
        // an unrelated tactical shortcut would normally omit the root.
        if let Some(mv) = self.cfg.force_root_move {
            let (key, orientation) = sym.canonical();
            if !self.tt.get(&key).is_some_and(|entry| {
                entry.pn == 0 && entry.best_move as usize == transform_pos(mv, orientation)
            }) {
                return Err("forced root move has no proof".into());
            }
            book.insert_oriented(key, orientation, mv);
            if board.pattern4(mv, FE_BLACK) != Pattern4::AFive {
                board.play(mv);
                sym.play(FE_BLACK, mv);
                let result = self.extract_white(
                    board,
                    &mut sym,
                    book_vct,
                    &mut vct_checker,
                    &mut cold_vct,
                    &mut book,
                    &mut visited_black,
                );
                sym.undo(FE_BLACK, mv);
                board.undo();
                result?;
            }
            return Ok(book);
        }

        self.extract_black(
            board,
            &mut sym,
            book_vct,
            &mut vct_checker,
            &mut cold_vct,
            &mut book,
            &mut visited_black,
        )?;
        Ok(book)
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_black(
        &self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        book_vct: VctConfig,
        vct_checker: &mut VctSolver,
        cold_vct: &mut VctSolver,
        book: &mut WinningBook,
        visited: &mut FastHashSet<u128>,
    ) -> Result<(), String> {
        let (canon_key, canon_sym) = sym.canonical();
        if !visited.insert(canon_key) {
            return Ok(());
        }

        // If immediate win or fast leaf VCT solves it directly, no book entry is needed.
        if board.p4_count(FE_BLACK, Pattern4::AFive) > 0 {
            return Ok(());
        }
        if board.p4_count(FE_WHITE, Pattern4::AFive) == 0
            && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0
        {
            return Ok(());
        }
        // Only omit a Black position from `WinningBook` if a COMPLETELY COLD VCT
        // solver proves it within a strict fraction of `book_vct.node_limit`.
        // This guarantees both independent full-board Verifier and cold runtime
        // lookups deterministically finish in <1ms without ever hitting `aborted`.
        let cold_cfg = VctConfig {
            max_threats: book_vct.max_threats,
            max_attack_moves: book_vct.max_attack_moves,
            node_limit: if book_vct.node_limit == 0 {
                0
            } else {
                (book_vct.node_limit / 3).max(2_000)
            },
        };
        cold_vct.clear_tt();
        if cold_vct
            .solve_vct_with_sym(board, sym, cold_cfg, false)
            .winning_move
            .is_some()
        {
            return Ok(());
        }

        let entry_opt = self.tt.get(&canon_key).copied();
        let actual_mv = if let Some(entry) = entry_opt {
            if entry.pn == 0 && (entry.best_move as usize) < BOARD_AREA {
                inverse_transform_pos(entry.best_move as usize, canon_sym)
            } else {
                // Fallback: cold-TT `book_vct` hit node_limit on a deep VCT leaf;
                // materialize its first move with an unbounded same-depth VCT so
                // cold-TT runtime/Verifier stays 100% deterministic!
                let unbounded_vct = VctConfig {
                    max_threats: book_vct.max_threats,
                    max_attack_moves: book_vct.max_attack_moves,
                    node_limit: 0,
                };
                vct_checker
                    .solve_vct_with_sym(board, sym, unbounded_vct, false)
                    .winning_move
                    .ok_or_else(|| {
                        format!(
                            "extract: unproven or missing best_move for key {canon_key:#x} (pn={}, dn={}, mv={})",
                            entry.pn, entry.dn, entry.best_move
                        )
                    })?
            }
        } else {
            let unbounded_vct = VctConfig {
                max_threats: book_vct.max_threats,
                max_attack_moves: book_vct.max_attack_moves,
                node_limit: 0,
            };
            vct_checker
                .solve_vct_with_sym(board, sym, unbounded_vct, false)
                .winning_move
                .ok_or_else(|| format!("extract: missing TT entry for key {canon_key:#x}"))?
        };
        if !board.is_empty(actual_mv) {
            return Err(format!(
                "extract: non-empty best_move {} for key {canon_key:#x}",
                format_coord(actual_mv)
            ));
        }

        book.insert_oriented(canon_key, canon_sym, actual_mv);

        board.play(actual_mv);
        sym.play(FE_BLACK, actual_mv);
        let res = self.extract_white(board, sym, book_vct, vct_checker, cold_vct, book, visited);
        sym.undo(FE_BLACK, actual_mv);
        board.undo();
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn extract_white(
        &self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        book_vct: VctConfig,
        vct_checker: &mut VctSolver,
        cold_vct: &mut VctSolver,
        book: &mut WinningBook,
        visited: &mut FastHashSet<u128>,
    ) -> Result<(), String> {
        if board.moves_left() == 0 {
            return Err("extract_white: board is full (draw)!".to_string());
        }
        if board.p4_count(FE_WHITE, Pattern4::AFive) > 0 {
            return Err("extract_white: White has immediate AFive!".to_string());
        }
        let black_fives = board.p4_count(FE_BLACK, Pattern4::AFive);
        if black_fives >= 2 {
            return Ok(());
        }
        if black_fives == 1 {
            let block = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
            board.play(block);
            sym.play(FE_WHITE, block);
            let res =
                self.extract_black(board, sym, book_vct, vct_checker, cold_vct, book, visited);
            sym.undo(FE_WHITE, block);
            board.undo();
            return res;
        }
        if board.p4_count(FE_WHITE, Pattern4::BFlex4) > 0 {
            return Err("extract_white: White has immediate BFlex4!".to_string());
        }
        if board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0 {
            let mut defs = [0_u16; BOARD_AREA];
            let n = generate_complete_flex4_defences(board, FE_BLACK, FE_WHITE, &mut defs);
            for &mv in &defs[..n] {
                let pos = mv as usize;
                board.play(pos);
                sym.play(FE_WHITE, pos);
                let res =
                    self.extract_black(board, sym, book_vct, vct_checker, cold_vct, book, visited);
                sym.undo(FE_WHITE, pos);
                board.undo();
                res?;
            }
            return Ok(());
        }

        // General White AND node: check EVERY empty square on the 15x15 board!
        let empties = *board.empty_cells();
        for w_idx in 0..4 {
            let mut w = empties.words[w_idx];
            let base = w_idx << 6;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                w &= w - 1;
                let pos = base + tz;
                board.play(pos);
                sym.play(FE_WHITE, pos);
                let res =
                    self.extract_black(board, sym, book_vct, vct_checker, cold_vct, book, visited);
                sym.undo(FE_WHITE, pos);
                board.undo();
                res?;
            }
        }
        Ok(())
    }

    #[inline]
    fn check_abort(&mut self) -> bool {
        if self.aborted {
            return true;
        }
        if self.cfg.max_nodes != 0 && self.dfpn_nodes >= self.cfg.max_nodes {
            self.aborted = true;
            return true;
        }
        if let Some(limit) = self.cfg.time_limit {
            if (self.dfpn_nodes & 63) == 0 && self.start_time.elapsed() >= limit {
                self.aborted = true;
                return true;
            }
        }
        false
    }

    #[inline]
    fn play_all(&mut self, board: &mut FastBoard, sym: &mut SymHashTracker, pos: usize) {
        let side = board.side_to_move();
        board.play(pos);
        sym.play(side, pos);
        if let Some(ev) = self.evaluator.as_deref_mut() {
            ev.before_move(
                if side == FE_BLACK { BLACK } else { WHITE },
                pos % BOARD_SIZE,
                pos / BOARD_SIZE,
            );
        }
    }

    #[inline]
    fn undo_all(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        side: usize,
        pos: usize,
    ) {
        if let Some(ev) = self.evaluator.as_deref_mut() {
            ev.after_undo(
                if side == FE_BLACK { BLACK } else { WHITE },
                pos % BOARD_SIZE,
                pos / BOARD_SIZE,
            );
        }
        sym.undo(side, pos);
        board.undo();
    }

    /// Core DFPN recursive routine (`MID`).
    ///
    /// Thresholds are expressed in `(th_pn, th_dn)` from Black's perspective
    /// (prove Black wins = `pn == 0`, disprove = `dn == 0`).
    fn mid(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        th_pn: u32,
        th_dn: u32,
        ply: usize,
    ) {
        let (canon_key, canon_sym) = sym.canonical();
        if let Some(&e) = self.tt.get(&canon_key) {
            if e.pn >= th_pn || e.dn >= th_dn {
                return;
            }
        }

        if self.check_abort() {
            return;
        }
        self.dfpn_nodes += 1;

        if self.cfg.progress_interval_nodes != 0
            && self.dfpn_nodes % self.cfg.progress_interval_nodes == 0
        {
            eprintln!(
                "[dfpn] nodes={} vct_calls={} vct_wins={} seal={}/{} tt={} elapsed={:.2}s",
                self.dfpn_nodes,
                self.vct_calls,
                self.vct_wins,
                self.seal_rescues,
                self.seal_checks,
                self.tt.len(),
                self.start_time.elapsed().as_secs_f64()
            );
        }

        let side = board.side_to_move();

        // === Terminal & fast VCT checks ===
        if side == FE_BLACK {
            let win = match self.cfg.force_root_move.filter(|_| ply == 0) {
                Some(mv) => (board.pattern4(mv, FE_BLACK) == Pattern4::AFive).then_some(mv),
                None => self.check_black_immediate_or_vct(board, sym),
            };
            if let Some(win_mv) = win {
                let cmv = transform_pos(win_mv, canon_sym) as u8;
                self.tt.insert(
                    canon_key,
                    DfpnEntry {
                        pn: 0,
                        dn: INF,
                        best_move: cmv,
                        proven_by_vct: true,
                    },
                );
                return;
            }
            if board.p4_count(FE_WHITE, Pattern4::AFive) >= 2 || board.moves_left() == 0 {
                self.store_disproven(canon_key);
                return;
            }
            if ply >= self.cfg.max_ply {
                self.incomplete = true;
                self.store_disproven(canon_key);
                return;
            }
        } else {
            // White (AND) node immediate checks.
            if board.p4_count(FE_WHITE, Pattern4::AFive) > 0 {
                self.store_disproven(canon_key);
                return;
            }
            let black_fives = board.p4_count(FE_BLACK, Pattern4::AFive);
            if black_fives >= 2 {
                self.tt.insert(
                    canon_key,
                    DfpnEntry {
                        pn: 0,
                        dn: INF,
                        best_move: 255,
                        proven_by_vct: true,
                    },
                );
                return;
            }
            if black_fives == 0 && board.p4_count(FE_WHITE, Pattern4::BFlex4) > 0 {
                self.store_disproven(canon_key);
                return;
            }
            if board.moves_left() == 0 || ply >= self.cfg.max_ply {
                self.incomplete |= board.moves_left() != 0;
                self.store_disproven(canon_key);
                return;
            }
        }

        // === Generate / fetch children for this node ===
        let (children, needs_full_seal) = if side == FE_BLACK {
            if let Some(mv) = self.cfg.force_root_move.filter(|_| ply == 0) {
                (vec![mv as u16], false)
            } else {
                let moves = self.get_or_children(board, sym, canon_key, canon_sym);
                // A unique mandatory five-block is exhaustive for proof purposes.
                self.incomplete |= moves.len() < board.moves_left()
                    && board.p4_count(FE_WHITE, Pattern4::AFive) == 0;
                (moves, false)
            }
        } else {
            self.get_and_children(board, sym, canon_key, canon_sym)
        };

        if children.is_empty() && !needs_full_seal {
            if side == FE_BLACK {
                self.store_disproven(canon_key);
            } else {
                // Forced defence node where White has zero surviving defences (e.g. double open-three) -> Black wins!
                self.tt.insert(
                    canon_key,
                    DfpnEntry {
                        pn: 0,
                        dn: INF,
                        best_move: 255,
                        proven_by_vct: true,
                    },
                );
            }
            return;
        }

        // === Main DFPN selection loop ===
        let mut children = children;
        loop {
            if self.check_abort() {
                return;
            }

            // Evaluate children's (pn, dn) from TT.
            let mut min_pn = INF;
            let mut second_pn = INF;
            let mut sum_pn = 0_u32;

            let mut min_dn = INF;
            let mut second_dn = INF;
            let mut sum_dn = 0_u32;

            let mut best_or_idx = 0_usize;
            let mut best_and_idx = 0_usize;
            let mut proven_or_move: Option<usize> = None;

            for (idx, &mv) in children.iter().enumerate() {
                let pos = mv as usize;
                // Compute child canonical hash without mutating NNUE/FastBoard!
                sym.play(side, pos);
                let (ckey, _) = sym.canonical();
                sym.undo(side, pos);

                let (cpn, cdn) = match self.tt.get(&ckey) {
                    Some(&ce) => (ce.pn, ce.dn),
                    None => {
                        // Strong policy-prior bias on unproven OR children so DFPN commits
                        // deeply to top NNUE-ranked Black attacks instead of BFS-spreading.
                        if side == FE_BLACK {
                            let r = idx as u32;
                            (1 + r * r * 4, 1)
                        } else {
                            (1, 1)
                        }
                    }
                };

                if side == FE_BLACK {
                    if cpn == 0 {
                        proven_or_move = Some(pos);
                        min_pn = 0;
                        sum_dn = INF;
                        break;
                    }
                    sum_dn = sat_add(sum_dn, cdn);
                    if cpn < min_pn {
                        second_pn = min_pn;
                        min_pn = cpn;
                        best_or_idx = idx;
                    } else if cpn < second_pn {
                        second_pn = cpn;
                    }
                } else {
                    if cdn == 0 {
                        min_dn = 0;
                        sum_pn = INF;
                        break;
                    }
                    sum_pn = sat_add(sum_pn, cpn);
                    if cdn < min_dn {
                        second_dn = min_dn;
                        min_dn = cdn;
                        best_and_idx = idx;
                    } else if cdn < second_dn {
                        second_dn = cdn;
                    }
                }
            }

            if side == FE_BLACK {
                let (cur_pn, cur_dn) = (min_pn, sum_dn);
                if let Some(win_mv) = proven_or_move {
                    let cmv = transform_pos(win_mv, canon_sym) as u8;
                    self.tt.insert(
                        canon_key,
                        DfpnEntry {
                            pn: 0,
                            dn: INF,
                            best_move: cmv,
                            proven_by_vct: false,
                        },
                    );
                    return;
                }
                self.tt.insert(
                    canon_key,
                    DfpnEntry {
                        pn: cur_pn,
                        dn: cur_dn,
                        best_move: 255,
                        proven_by_vct: false,
                    },
                );
                if cur_pn >= th_pn || cur_dn >= th_dn {
                    return;
                }

                // Expand best Black OR child.
                let chosen_pos = children[best_or_idx] as usize;
                sym.play(FE_BLACK, chosen_pos);
                let (ckey, _) = sym.canonical();
                sym.undo(FE_BLACK, chosen_pos);
                let c_dn = self.tt.get(&ckey).map_or(1, |e| e.dn);

                let eps_pn = sat_add(second_pn, 1 + second_pn / 4);
                let child_th_pn = th_pn.min(eps_pn);
                let child_th_dn = sat_add(th_dn.saturating_sub(cur_dn), c_dn);

                self.play_all(board, sym, chosen_pos);
                self.mid(board, sym, child_th_pn, child_th_dn, ply + 1);
                self.undo_all(board, sym, FE_BLACK, chosen_pos);
            } else {
                let (cur_pn, cur_dn) = (sum_pn, min_dn);

                // If every currently tracked White defence is proven (`sum_pn == 0`),
                // perform the 100% mathematically sound FULL-BOARD COMPLETENESS SEAL
                // before allowing this White AND node to be marked PROVEN!
                if cur_pn == 0 && needs_full_seal {
                    self.seal_checks += 1;
                    let missed = self.find_unproven_white_moves(board, sym, &children, ply);
                    if !missed.is_empty() {
                        self.seal_rescues += missed.len() as u64;
                        let extra = self.extra_defences.entry(canon_key).or_default();
                        for m in missed {
                            if !children.contains(&m) {
                                children.push(m);
                                let cm = transform_pos(m as usize, canon_sym) as u8;
                                if !extra.contains(&cm) {
                                    extra.push(cm);
                                }
                            }
                        }
                        // Loop again with the newly added White defences!
                        continue;
                    }
                }

                if cur_pn == 0 {
                    self.tt.insert(
                        canon_key,
                        DfpnEntry {
                            pn: 0,
                            dn: INF,
                            best_move: 255,
                            proven_by_vct: false,
                        },
                    );
                    return;
                }

                self.tt.insert(
                    canon_key,
                    DfpnEntry {
                        pn: cur_pn,
                        dn: cur_dn,
                        best_move: 255,
                        proven_by_vct: false,
                    },
                );
                if cur_pn >= th_pn || cur_dn >= th_dn {
                    return;
                }

                // Expand best White AND child (smallest dn = easiest to refute Black).
                let chosen_pos = children[best_and_idx] as usize;
                sym.play(FE_WHITE, chosen_pos);
                let (ckey, _) = sym.canonical();
                sym.undo(FE_WHITE, chosen_pos);
                let c_pn = self.tt.get(&ckey).map_or(1, |e| e.pn);

                let child_th_pn = sat_add(th_pn.saturating_sub(cur_pn), c_pn);
                let eps_dn = sat_add(second_dn, 1 + second_dn / 4);
                let child_th_dn = th_dn.min(eps_dn);

                self.play_all(board, sym, chosen_pos);
                self.mid(board, sym, child_th_pn, child_th_dn, ply + 1);
                self.undo_all(board, sym, FE_WHITE, chosen_pos);
            }
        }
    }

    #[inline]
    fn store_disproven(&mut self, canon_key: u128) {
        self.tt.insert(
            canon_key,
            DfpnEntry {
                pn: INF,
                dn: 0,
                best_move: 255,
                proven_by_vct: false,
            },
        );
    }

    /// Check if Black wins immediately (`AFive`, `BFlex4`, or leaf VCT).
    fn check_black_immediate_or_vct(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
    ) -> Option<usize> {
        if board.p4_count(FE_BLACK, Pattern4::AFive) > 0 {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
            if pos < BOARD_AREA {
                return Some(pos);
            }
        }
        if board.p4_count(FE_WHITE, Pattern4::AFive) == 0
            && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0
        {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::BFlex4) as usize;
            if pos < BOARD_AREA {
                return Some(pos);
            }
        }
        self.counted_vct(board, sym, self.cfg.leaf_vct, false)
            .winning_move
    }

    /// Generate (or retrieve cached) ordered Black OR-node candidate moves
    /// (deduplicated by child canonical symmetry).
    fn get_or_children(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        canon_key: u128,
        canon_sym: usize,
    ) -> Vec<u16> {
        if let Some(cached) = self.or_cands.get(&canon_key) {
            return cached
                .iter()
                .map(|&cm| inverse_transform_pos(cm as usize, canon_sym) as u16)
                .collect();
        }

        // Forced five-block if White has an immediate AFive.
        if board.p4_count(FE_WHITE, Pattern4::AFive) > 0 {
            let block = find_p4_pos(board, FE_WHITE, Pattern4::AFive);
            if block != NONE_MOVE && (block as usize) < BOARD_AREA {
                let cm = transform_pos(block as usize, canon_sym) as u8;
                self.or_cands.insert(canon_key, vec![cm]);
                return vec![block];
            }
            return Vec::new();
        }

        // If White has an open-three (BFlex4 next move), Black MUST play a four-counter
        // or block White's BFlex4!
        let mut raw = Vec::with_capacity(64);
        if board.p4_count(FE_WHITE, Pattern4::BFlex4) > 0 {
            let mut defs = [0_u16; BOARD_AREA];
            let n = generate_complete_flex4_defences(board, FE_WHITE, FE_BLACK, &mut defs);
            raw.extend_from_slice(&defs[..n]);
        } else {
            let cands = board.empty_candidates();
            cands.for_each_bit(|p| raw.push(p as u16));
        }

        if raw.is_empty() {
            return raw;
        }

        // Score using Mix9svq Policy (if available) + tactical Pattern4 bonus.
        let mut scored: Vec<(u16, f32)> = if let Some(ev) = self.evaluator.as_deref_mut() {
            let mut pscores = vec![0.0_f32; raw.len()];
            ev.evaluate_policy_moves(BLACK, &raw, &mut pscores);
            raw.iter()
                .copied()
                .zip(pscores.into_iter())
                .map(|(pos, ps)| {
                    let bonus = black_tactical_bonus(board, pos as usize);
                    (pos, ps + bonus)
                })
                .collect()
        } else {
            raw.iter()
                .copied()
                .map(|pos| (pos, classical_priority(board, pos as usize, FE_BLACK)))
                .collect()
        };

        scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        // Deduplicate symmetric child positions, keeping the top `black_width` plus all threats.
        let mut selected = Vec::with_capacity(self.cfg.black_width.min(scored.len()) + 8);
        let mut seen_keys: Vec<u128> = Vec::with_capacity(self.cfg.black_width + 8);
        for &(pos, _) in &scored {
            let is_threat = board.pattern4(pos as usize, FE_BLACK) >= Pattern4::HFlex3;
            if selected.len() >= self.cfg.black_width && !is_threat {
                continue;
            }
            sym.play(FE_BLACK, pos as usize);
            let (ckey, _) = sym.canonical();
            sym.undo(FE_BLACK, pos as usize);
            if !seen_keys.contains(&ckey) {
                seen_keys.push(ckey);
                selected.push(pos);
            }
        }

        let canon_vec: Vec<u8> = selected
            .iter()
            .map(|&p| transform_pos(p as usize, canon_sym) as u8)
            .collect();
        self.or_cands.insert(canon_key, canon_vec);
        selected
    }

    /// Generate (or retrieve cached) White AND-node defences (deduplicated by child
    /// canonical symmetry). Returns `(defences, needs_full_seal)`.
    fn get_and_children(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        canon_key: u128,
        canon_sym: usize,
    ) -> (Vec<u16>, bool) {
        // 1. Exact single forced five-block (already complete, no full-board seal needed).
        let black_fives = board.p4_count(FE_BLACK, Pattern4::AFive);
        if black_fives == 1 {
            let block = find_p4_pos(board, FE_BLACK, Pattern4::AFive);
            return if block != NONE_MOVE && (block as usize) < BOARD_AREA {
                (vec![block], false)
            } else {
                (Vec::new(), false)
            };
        }

        // 2. Exact complete defence set against Black BFlex4 (already complete, no seal needed).
        if board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0 {
            let mut defs = [0_u16; BOARD_AREA];
            let n = generate_complete_flex4_defences(board, FE_BLACK, FE_WHITE, &mut defs);
            let mut list: Vec<u16> = defs[..n].to_vec();
            self.sort_white_defences(board, &mut list);
            dedup_moves_by_symmetry(sym, FE_WHITE, &mut list);
            return (list, false);
        }

        // 3. General White AND node (requires full-board completeness seal before PROVEN!).
        if let Some(cached) = self.and_cands.get(&canon_key) {
            let mut list: Vec<u16> = cached
                .iter()
                .map(|&cm| inverse_transform_pos(cm as usize, canon_sym) as u16)
                .collect();
            if let Some(extra) = self.extra_defences.get(&canon_key) {
                for &cm in extra {
                    let actual = inverse_transform_pos(cm as usize, canon_sym) as u16;
                    if !list.contains(&actual) {
                        list.push(actual);
                    }
                }
            }
            return (list, true);
        }

        // Try a fast heuristic Pass-VCT to get an ultra-tight initial relevant defence set!
        // Soundness is unaffected because `find_unproven_white_moves` still performs a
        // full-board 225-cell completeness seal before any White node can become PROVEN.
        let fast_pass_cfg = VctConfig {
            max_threats: self.cfg.seal_vct.max_threats,
            max_attack_moves: self.cfg.seal_vct.max_attack_moves,
            node_limit: {
                let target = 2_500_u64;
                if self.cfg.seal_vct.node_limit == 0 {
                    target
                } else {
                    target.min(self.cfg.seal_vct.node_limit)
                }
            },
        };
        board.play_pass();
        sym.play_pass();
        let pass_vct = self.counted_vct(board, sym, fast_pass_cfg, true);
        sym.undo_pass();
        board.undo();

        let mut list = Vec::with_capacity(64);
        if pass_vct.winning_move.is_some() {
            let rel = pass_vct.relevant_cells;
            let empties = *board.empty_cells();
            for w_idx in 0..4 {
                let mut w = empties.words[w_idx];
                let base = w_idx << 6;
                while w != 0 {
                    let tz = w.trailing_zeros() as usize;
                    w &= w - 1;
                    let pos = base + tz;
                    // Include every square touching the Pass-VCT footprint plus any
                    // White counter-threat (KBlock3 / HFlex3 / EBlock4+).
                    if rel.test(pos) || board.pattern4(pos, FE_WHITE) >= Pattern4::KBlock3 {
                        list.push(pos as u16);
                    }
                }
            }
        } else {
            // No direct Pass-VCT yet: start with all local empty candidates.
            let cands = board.empty_candidates();
            cands.for_each_bit(|p| list.push(p as u16));
        }

        self.sort_white_defences(board, &mut list);
        dedup_moves_by_symmetry(sym, FE_WHITE, &mut list);

        // Ultra-fast pre-filter: only check 1-ply immediate wins and tiny pure VCF
        // (<= 300 nodes, < 10us) so bad Black moves are refuted cheaply without
        // burning heavy VCT calls across 40+ White replies.
        let fast_vcf_cfg = VctConfig {
            max_threats: 0,
            max_attack_moves: 10,
            node_limit: 300,
        };
        let mut surviving = Vec::with_capacity(list.len());
        for &mv in &list {
            let pos = mv as usize;
            board.play(pos);
            sym.play(FE_WHITE, pos);
            let (ckey, csym) = sym.canonical();
            let proven_fast = if self.tt.get(&ckey).is_some_and(|e| e.pn == 0) {
                true
            } else if board.p4_count(FE_BLACK, Pattern4::AFive) > 0
                || (board.p4_count(FE_WHITE, Pattern4::AFive) == 0
                    && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0)
            {
                self.tt.insert(
                    ckey,
                    DfpnEntry {
                        pn: 0,
                        dn: INF,
                        best_move: 255,
                        proven_by_vct: true,
                    },
                );
                true
            } else {
                let out = self.counted_vct(board, sym, fast_vcf_cfg, false);
                if let Some(win_mv) = out.winning_move {
                    let cmv = transform_pos(win_mv, csym) as u8;
                    self.tt.insert(
                        ckey,
                        DfpnEntry {
                            pn: 0,
                            dn: INF,
                            best_move: cmv,
                            proven_by_vct: true,
                        },
                    );
                    true
                } else {
                    false
                }
            };
            sym.undo(FE_WHITE, pos);
            board.undo();

            if !proven_fast {
                surviving.push(mv);
            }
        }
        list = surviving;

        let canon_vec: Vec<u8> = list
            .iter()
            .map(|&p| transform_pos(p as usize, canon_sym) as u8)
            .collect();
        self.and_cands.insert(canon_key, canon_vec);

        if let Some(extra) = self.extra_defences.get(&canon_key) {
            for &cm in extra {
                let actual = inverse_transform_pos(cm as usize, canon_sym) as u16;
                if !list.contains(&actual) {
                    list.push(actual);
                }
            }
        }

        (list, true)
    }

    fn sort_white_defences(&mut self, board: &FastBoard, list: &mut [u16]) {
        if list.len() <= 1 {
            return;
        }
        let mut scored: Vec<(u16, f32)> = if let Some(ev) = self.evaluator.as_deref_mut() {
            let mut pscores = vec![0.0_f32; list.len()];
            ev.evaluate_policy_moves(WHITE, list, &mut pscores);
            list.iter()
                .copied()
                .zip(pscores.into_iter())
                .map(|(pos, ps)| {
                    let bonus = if board.pattern4(pos as usize, FE_WHITE) >= Pattern4::EBlock4 {
                        2.0
                    } else {
                        0.0
                    };
                    (pos, ps + bonus)
                })
                .collect()
        } else {
            list.iter()
                .copied()
                .map(|pos| (pos, classical_priority(board, pos as usize, FE_WHITE)))
                .collect()
        };
        scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (dst, &(pos, _)) in list.iter_mut().zip(scored.iter()) {
            *dst = pos;
        }
    }

    /// Full-board completeness check for a White AND node whose tracked defences
    /// are all proven: inspect EVERY remaining empty cell on the 15x15 board and
    /// return any cell where Black is NOT immediately proven by VCT/TT.
    ///
    /// When many far-away White cells remain unproven (typically early in the
    /// game when Black has only 2 stones and needs 1 quiet move before VCT),
    /// attempts to prove the White-Pass subproblem once and instantiate that
    /// proven strategy across every disjoint far-away cell in O(1) per cell.
    fn find_unproven_white_moves(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        already_checked: &[u16],
        ply: usize,
    ) -> Vec<u16> {
        let mut checked_bb = Bitboard225::empty();
        for &m in already_checked {
            checked_bb.set(m as usize);
        }

        // Probe White-Pass once before scanning up to ~200 empty squares: in Freestyle,
        // if Black has no `seal_vct` win even when White passes, running 50k-node `seal_vct`
        // across 200 individual White replies is guaranteed to burn millions of wasted nodes.
        // Skipping `seal_vct` on unproven cells only moves them to `missed` (100% sound!).
        board.play_pass();
        sym.play_pass();
        let pass_has_vct = self
            .counted_vct(board, sym, self.cfg.seal_vct, false)
            .winning_move
            .is_some();
        sym.undo_pass();
        board.undo();

        let mut missed = Vec::new();
        let empties = *board.empty_cells();
        for w_idx in 0..4 {
            let mut w = empties.words[w_idx] & !checked_bb.words[w_idx];
            let base = w_idx << 6;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                w &= w - 1;
                let pos = base + tz;

                board.play(pos);
                sym.play(FE_WHITE, pos);
                let (ckey, csym) = sym.canonical();

                let already_proven = self.tt.get(&ckey).is_some_and(|e| e.pn == 0);
                let proven_now = if already_proven {
                    true
                } else if board.p4_count(FE_BLACK, Pattern4::AFive) > 0 {
                    true
                } else if board.p4_count(FE_WHITE, Pattern4::AFive) == 0
                    && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0
                {
                    true
                } else if pass_has_vct {
                    let out = self.counted_vct(board, sym, self.cfg.seal_vct, false);
                    if let Some(win_mv) = out.winning_move {
                        let cmv = transform_pos(win_mv, csym) as u8;
                        self.tt.insert(
                            ckey,
                            DfpnEntry {
                                pn: 0,
                                dn: INF,
                                best_move: cmv,
                                proven_by_vct: true,
                            },
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                sym.undo(FE_WHITE, pos);
                board.undo();

                if !proven_now {
                    missed.push(pos as u16);
                }
            }
        }

        // Batch-resolve disjoint far-away White moves using a single White-Pass proof template!
        if missed.len() >= 8 && ply + 2 < self.cfg.max_ply {
            if let Some((template, danger_zone)) = self.try_build_pass_template(board, sym, ply) {
                let mut remaining = Vec::new();
                for &w_mv in &missed {
                    let w_pos = w_mv as usize;
                    if !danger_zone.test(w_pos) {
                        board.play(w_pos);
                        sym.play(FE_WHITE, w_pos);
                        let ok = self.instantiate_template(board, sym, &template);
                        sym.undo(FE_WHITE, w_pos);
                        board.undo();
                        if ok {
                            continue;
                        }
                    }
                    remaining.push(w_mv);
                }
                missed = remaining;
            }
        }

        missed
    }

    /// Prove a White-to-move position assuming White passes, batch-instantiate
    /// all disjoint far-away White replies into a `WinningBook`, and return
    /// `(book, remaining_white_moves)` where `remaining_white_moves` are the
    /// exact symmetry-deduplicated White replies (inside the danger zone or
    /// unproven by direct VCT) that still need independent parallel solving!
    pub fn prove_pass_split(
        &mut self,
        board: &mut FastBoard,
        book_vct: VctConfig,
    ) -> Result<(WinningBook, Vec<usize>), String> {
        self.reset_attempt();
        self.check_root(board, FE_WHITE)?;
        if let Some(ev) = self.evaluator.as_deref_mut() {
            sync_evaluator_from_fast_board(ev, board);
        }

        let mut sym = SymHashTracker::from_board(board);
        let pass_budget = if self.cfg.max_nodes == 0 {
            500_000
        } else {
            self.cfg.max_nodes
        };
        let (template, _danger_zone) = self
            .try_build_pass_template_with_budget(board, &mut sym, 0, pass_budget, 8_192)
            .ok_or_else(|| "failed to prove White-Pass subproblem".to_string())?;

        // Collect only the actual occupied moves used by the PassTemplate itself;
        // soundness is guaranteed because `extract_black` exhaustively verifies every
        // White reply on the entire 15x15 board for each candidate `wpos`!
        let mut template_moves = Bitboard225::empty();
        collect_template_moves(&template, &mut template_moves);

        let mut book = WinningBook::new(book_vct.max_threats as u16);
        let mut remaining_pairs: Vec<(u128, usize)> = Vec::new();
        let mut seen_rem_keys: FastHashSet<u128> = FastHashSet::default();
        let mut covered_keys: FastHashSet<u128> = FastHashSet::default();
        let mut vct_checker = VctSolver::new(1 << 20);
        let mut cold_vct = VctSolver::new(1 << 14);

        let empties = *board.empty_cells();
        for w_idx in 0..4 {
            let mut w = empties.words[w_idx];
            let base = w_idx << 6;
            while w != 0 {
                if let Some(limit) = self.cfg.time_limit {
                    if self.start_time.elapsed() >= limit {
                        return Err("pass-split timed out during empty-cell scan".to_string());
                    }
                }
                let tz = w.trailing_zeros() as usize;
                w &= w - 1;
                let wpos = base + tz;

                board.play(wpos);
                sym.play(FE_WHITE, wpos);
                let (ckey, _) = sym.canonical();

                if covered_keys.contains(&ckey) {
                    sym.undo(FE_WHITE, wpos);
                    board.undo();
                    continue;
                }

                // Check immediate Black win or fast leaf VCT first.
                let fast_win = board.p4_count(FE_BLACK, Pattern4::AFive) > 0
                    || (board.p4_count(FE_WHITE, Pattern4::AFive) == 0
                        && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0)
                    || vct_checker
                        .solve_vct_with_sym(board, &mut sym, book_vct, false)
                        .winning_move
                        .is_some();

                if fast_win {
                    covered_keys.insert(ckey);
                } else {
                    let mut covered = false;
                    if !template_moves.test(wpos)
                        && self.instantiate_template(board, &mut sym, &template)
                    {
                        let mut tmp_book = WinningBook::new(book_vct.max_threats as u16);
                        let mut tmp_visited = FastHashSet::default();
                        if self
                            .extract_black(
                                board,
                                &mut sym,
                                book_vct,
                                &mut vct_checker,
                                &mut cold_vct,
                                &mut tmp_book,
                                &mut tmp_visited,
                            )
                            .is_ok()
                        {
                            book.merge_from(&tmp_book)
                                .map_err(|e| format!("book merge failed: {e}"))?;
                            covered_keys.insert(ckey);
                            covered = true;
                        }
                    }
                    if !covered && seen_rem_keys.insert(ckey) {
                        remaining_pairs.push((ckey, wpos));
                    }
                }

                sym.undo(FE_WHITE, wpos);
                board.undo();
            }
        }

        let remaining: Vec<usize> = remaining_pairs
            .into_iter()
            .filter(|(ckey, _)| !covered_keys.contains(ckey))
            .map(|(_, pos)| pos)
            .collect();

        // Sort remaining White replies by NNUE White policy (hardest defences first).
        let mut rem_u16: Vec<u16> = remaining.iter().map(|&p| p as u16).collect();
        self.sort_white_defences(board, &mut rem_u16);
        let sorted_rem: Vec<usize> = rem_u16.into_iter().map(|p| p as usize).collect();

        Ok((book, sorted_rem))
    }

    /// Prove the current White AND node assuming White passes, then extract a
    /// `PassTemplate` together with its conservative `danger_zone` footprint.
    fn try_build_pass_template(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        ply: usize,
    ) -> Option<(PassTemplate, Bitboard225)> {
        self.try_build_pass_template_with_budget(board, sym, ply, 6_000, 256)
    }

    fn try_build_pass_template_with_budget(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        ply: usize,
        pass_budget: u64,
        max_template_nodes: usize,
    ) -> Option<(PassTemplate, Bitboard225)> {
        let saved_max_nodes = self.cfg.max_nodes;
        if saved_max_nodes == 0 || self.dfpn_nodes + pass_budget < saved_max_nodes {
            self.cfg.max_nodes = self.dfpn_nodes + pass_budget;
        }
        let saved_aborted = self.aborted;

        board.play_pass();
        sym.play_pass();
        // NOTE: Mix9svqEvaluator depends only on stones on the board, so Pass leaves it synced!
        let mid_ply = if ply == 0 && self.cfg.force_root_move.is_some() {
            0
        } else {
            ply + 1
        };
        self.mid(board, sym, INF - 1, INF - 1, mid_ply);
        let (pass_key, _) = sym.canonical();
        let proven = self.tt.get(&pass_key).is_some_and(|e| e.pn == 0);

        let mut danger_zone = Bitboard225::empty();
        let template = if proven {
            // Mark all existing White stones' +/-4 line neighborhood so any disjoint
            // new White stone `w` starts completely isolated.
            for p in 0..BOARD_AREA {
                if board.is_white(p) {
                    mark_line_neighborhood(p, &mut danger_zone);
                }
            }
            let mut visited = FastHashSet::default();
            self.extract_pass_template_black(
                board,
                sym,
                &mut danger_zone,
                &mut visited,
                max_template_nodes,
            )
        } else {
            None
        };

        sym.undo_pass();
        board.undo();

        self.cfg.max_nodes = saved_max_nodes;
        self.aborted = saved_aborted;

        template.map(|t| (t, danger_zone))
    }

    fn extract_pass_template_black(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        danger_zone: &mut Bitboard225,
        visited: &mut FastHashSet<u128>,
        max_template_nodes: usize,
    ) -> Option<PassTemplate> {
        // Immediate wins or leaf VCTs form leaves of the template.
        if board.p4_count(FE_BLACK, Pattern4::AFive) > 0 {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
            if pos < BOARD_AREA {
                mark_line_neighborhood(pos, danger_zone);
                return Some(PassTemplate::VctLeaf);
            }
        }
        if board.p4_count(FE_WHITE, Pattern4::AFive) == 0
            && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0
        {
            let pos = find_p4_pos(board, FE_BLACK, Pattern4::BFlex4) as usize;
            if pos < BOARD_AREA {
                mark_line_neighborhood(pos, danger_zone);
                return Some(PassTemplate::VctLeaf);
            }
        }
        let out = self.counted_vct(board, sym, self.cfg.seal_vct, true);
        if out.winning_move.is_some() {
            or_bitboard(danger_zone, &out.relevant_cells);
            return Some(PassTemplate::VctLeaf);
        }

        let (canon_key, canon_sym) = sym.canonical();
        if visited.len() > max_template_nodes {
            return None;
        }
        visited.insert(canon_key);

        let entry = self.tt.get(&canon_key).copied()?;
        if entry.pn != 0 || (entry.best_move as usize) >= BOARD_AREA {
            return None;
        }
        let actual_mv = inverse_transform_pos(entry.best_move as usize, canon_sym);
        if !board.is_empty(actual_mv) {
            return None;
        }
        mark_line_neighborhood(actual_mv, danger_zone);

        board.play(actual_mv);
        sym.play(FE_BLACK, actual_mv);

        let mut branches = Vec::new();
        let ok = if board.p4_count(FE_WHITE, Pattern4::AFive) > 0 {
            false
        } else if board.p4_count(FE_BLACK, Pattern4::AFive) >= 2 {
            true
        } else if board.p4_count(FE_BLACK, Pattern4::AFive) == 1 {
            let block = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
            mark_line_neighborhood(block, danger_zone);
            board.play(block);
            sym.play(FE_WHITE, block);
            let sub = self.extract_pass_template_black(
                board,
                sym,
                danger_zone,
                visited,
                max_template_nodes,
            );
            sym.undo(FE_WHITE, block);
            board.undo();
            if let Some(child) = sub {
                branches.push((block as u8, child));
                true
            } else {
                false
            }
        } else if board.p4_count(FE_WHITE, Pattern4::BFlex4) > 0 {
            false
        } else {
            // Collect only non-VCT-killed White replies into `branches`, while marking
            // their +/-4 neighborhood and every leaf VCT footprint into `danger_zone`!
            let mut all_ok = true;
            let empties = *board.empty_cells();
            'outer: for w_idx in 0..4 {
                let mut w = empties.words[w_idx];
                let base = w_idx << 6;
                while w != 0 {
                    let tz = w.trailing_zeros() as usize;
                    w &= w - 1;
                    let wpos = base + tz;

                    board.play(wpos);
                    sym.play(FE_WHITE, wpos);
                    let fast_win = board.p4_count(FE_BLACK, Pattern4::AFive) > 0
                        || (board.p4_count(FE_WHITE, Pattern4::AFive) == 0
                            && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0);
                    if fast_win {
                        sym.undo(FE_WHITE, wpos);
                        board.undo();
                        continue;
                    }
                    let vout = self.counted_vct(board, sym, self.cfg.seal_vct, true);
                    if vout.winning_move.is_some() {
                        or_bitboard(danger_zone, &vout.relevant_cells);
                        sym.undo(FE_WHITE, wpos);
                        board.undo();
                        continue;
                    }

                    // Tough White defence: must be expanded in template.
                    mark_line_neighborhood(wpos, danger_zone);
                    let sub = self.extract_pass_template_black(
                        board,
                        sym,
                        danger_zone,
                        visited,
                        max_template_nodes,
                    );
                    sym.undo(FE_WHITE, wpos);
                    board.undo();
                    if let Some(child) = sub {
                        branches.push((wpos as u8, child));
                    } else {
                        all_ok = false;
                        break 'outer;
                    }
                }
            }
            all_ok
        };

        sym.undo(FE_BLACK, actual_mv);
        board.undo();

        if ok {
            Some(PassTemplate::BlackMove {
                mv: actual_mv as u8,
                branches,
            })
        } else {
            None
        }
    }

    /// Instantiate a proven `PassTemplate` on a disjoint board `B + w` by writing
    /// every internal `BlackMove` directly into `self.tt`.
    fn instantiate_template(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        node: &PassTemplate,
    ) -> bool {
        match node {
            PassTemplate::VctLeaf => true,
            PassTemplate::BlackMove { mv, branches } => {
                let m = *mv as usize;
                if !board.is_empty(m) {
                    return false;
                }
                let (ckey, csym) = sym.canonical();
                let cmv = transform_pos(m, csym) as u8;

                board.play(m);
                sym.play(FE_BLACK, m);
                let mut ok = board.p4_count(FE_WHITE, Pattern4::AFive) == 0;
                if ok {
                    for (w_mv, child) in branches {
                        let wp = *w_mv as usize;
                        if !board.is_empty(wp) {
                            ok = false;
                            break;
                        }
                        board.play(wp);
                        sym.play(FE_WHITE, wp);
                        ok = self.instantiate_template(board, sym, child);
                        sym.undo(FE_WHITE, wp);
                        board.undo();
                        if !ok {
                            break;
                        }
                    }
                }
                sym.undo(FE_BLACK, m);
                board.undo();

                if ok {
                    self.tt.insert(
                        ckey,
                        DfpnEntry {
                            pn: 0,
                            dn: INF,
                            best_move: cmv,
                            proven_by_vct: false,
                        },
                    );
                }
                ok
            }
        }
    }
}

/// Strategy tree extracted from a White-Pass proof for O(1) instantiation across
/// disjoint far-away White moves.
#[derive(Clone, Debug)]
enum PassTemplate {
    VctLeaf,
    BlackMove {
        mv: u8,
        branches: Vec<(u8, PassTemplate)>,
    },
}

fn collect_template_moves(node: &PassTemplate, bb: &mut Bitboard225) {
    if let PassTemplate::BlackMove { mv, branches } = node {
        bb.set(*mv as usize);
        for (w, child) in branches {
            bb.set(*w as usize);
            collect_template_moves(child, bb);
        }
    }
}

#[inline]
fn dedup_moves_by_symmetry(sym: &mut SymHashTracker, side: usize, list: &mut Vec<u16>) {
    if list.len() <= 1 {
        return;
    }
    let mut seen: Vec<u128> = Vec::with_capacity(list.len());
    list.retain(|&mv| {
        sym.play(side, mv as usize);
        let (ckey, _) = sym.canonical();
        sym.undo(side, mv as usize);
        if seen.contains(&ckey) {
            false
        } else {
            seen.push(ckey);
            true
        }
    });
}

#[inline]
fn black_tactical_bonus(board: &FastBoard, pos: usize) -> f32 {
    match board.pattern4(pos, FE_BLACK) {
        Pattern4::CBlock4Flex3 => 4.0,
        Pattern4::FFlex3x2 => 3.5,
        Pattern4::DBlock4Plus => 2.5,
        Pattern4::GFlex3Plus => 2.0,
        Pattern4::EBlock4 => 1.5,
        Pattern4::HFlex3 => 1.2,
        Pattern4::IBlock3Plus | Pattern4::JFlex2x2 => 0.4,
        _ => 0.0,
    }
}

#[inline]
fn classical_priority(board: &FastBoard, pos: usize, side: usize) -> f32 {
    const SELF_W: [f32; 14] = [
        0.0, 0.0, 18.0, 22.0, 55.0, 65.0, 130.0, 175.0, 290.0, 210.0, 275.0, 420.0, 700.0, 1200.0,
    ];
    const OPPO_W: [f32; 14] = [
        0.0, 0.0, 14.0, 18.0, 45.0, 55.0, 110.0, 150.0, 240.0, 180.0, 230.0, 360.0, 600.0, 1000.0,
    ];
    let oppo = side ^ 1;
    SELF_W[board.pattern4(pos, side) as usize] + OPPO_W[board.pattern4(pos, oppo) as usize]
}

/// Return the top-`limit` symmetry-deduplicated Black candidate moves ranked by
/// `Mix9svq` Policy + tactical bonus (useful for external candidate selection).
pub fn ranked_black_candidates(
    board: &mut FastBoard,
    evaluator: Option<&mut Mix9svqEvaluator>,
    limit: usize,
) -> Vec<usize> {
    assert_eq!(board.rule(), RuleSet::Freestyle);
    assert_eq!(board.side_to_move(), FE_BLACK);
    let mut cfg = DfpnConfig::default();
    cfg.black_width = limit.max(1);
    let mut solver = FreestyleDfpnSolver::new(cfg, evaluator);
    if let Some(ev) = solver.evaluator.as_deref_mut() {
        sync_evaluator_from_fast_board(ev, board);
    }
    let mut sym = SymHashTracker::from_board(board);
    let (ckey, csym) = sym.canonical();
    solver
        .get_or_children(board, &mut sym, ckey, csym)
        .into_iter()
        .map(|m| m as usize)
        .collect()
}

/// Synchronize a `Mix9svqEvaluator` directly from a `FastBoard` (replaying occupied stones).
pub fn sync_evaluator_from_fast_board(ev: &mut Mix9svqEvaluator, board: &FastBoard) {
    ev.init_empty_board();
    for pos in 0..BOARD_AREA {
        let x = pos % BOARD_SIZE;
        let y = pos / BOARD_SIZE;
        match board.cell_bits(pos) {
            0b10 => ev.before_move(BLACK, x, y),
            0b01 => ev.before_move(WHITE, x, y),
            _ => {}
        }
    }
}

/// Statistics returned by the independent full-board mathematical `Verifier`.
#[derive(Clone, Debug)]
pub struct VerifyReport {
    pub unique_black_nodes: usize,
    pub book_hits: usize,
    pub vct_leaf_wins: usize,
    pub immediate_wins: usize,
    pub white_branches_checked: u64,
    pub max_ply: usize,
    pub elapsed: Duration,
}

/// **100% Independent Full-Board Mathematical Verifier.**
///
/// Uses ONLY the exported `WinningBook` and a clean deterministic `VctSolver`
/// (zero DFPN state, zero NNUE). At every non-forced White node, checks EVERY
/// single empty square on the 15x15 board (`0..225`) without exception!
pub fn verify_winning_book(
    initial_board: &FastBoard,
    book: &WinningBook,
    vct_cfg: VctConfig,
) -> Result<VerifyReport, String> {
    let mut dummy_patches: Option<&mut WinningBook> = None;
    verify_winning_book_inner(initial_board, book, &mut dummy_patches, vct_cfg)
}

/// Verify a `WinningBook` and automatically materialize any VCT leaf that exceeds
/// `vct_cfg.node_limit` (using pure unbounded VCT, zero DFPN/NNUE) into `book`
/// so that subsequent strict `verify_winning_book(..., vct_cfg)` and cold runtime
/// lookups succeed deterministically within `vct_cfg.node_limit`.
pub fn verify_and_seal_winning_book(
    initial_board: &FastBoard,
    book: &mut WinningBook,
    vct_cfg: VctConfig,
) -> Result<(VerifyReport, usize), String> {
    let base = book.clone();
    let mut patched = WinningBook::new(book.vct_max_depth);
    let mut patch_opt = Some(&mut patched);
    let rep = verify_winning_book_inner(initial_board, &base, &mut patch_opt, vct_cfg)?;
    let added = patched.len();
    book.merge_from(&patched)
        .map_err(|e| format!("book merge failed: {e}"))?;
    Ok((rep, added))
}

fn verify_winning_book_inner(
    initial_board: &FastBoard,
    book: &WinningBook,
    patch_book: &mut Option<&mut WinningBook>,
    vct_cfg: VctConfig,
) -> Result<VerifyReport, String> {
    check_start(initial_board)?;
    let start = Instant::now();
    let mut board = initial_board.clone();
    let mut sym = SymHashTracker::from_board(&board);
    let mut vct = VctSolver::new(1 << 21);
    let mut verified_black: FastHashSet<u128> = FastHashSet::default();
    let mut vct_verified: FastHashSet<u128> = FastHashSet::default();
    let mut report = VerifyReport {
        unique_black_nodes: 0,
        book_hits: 0,
        vct_leaf_wins: 0,
        immediate_wins: 0,
        white_branches_checked: 0,
        max_ply: 0,
        elapsed: Duration::ZERO,
    };

    let mut path = Vec::new();
    if board.side_to_move() == FE_BLACK {
        verify_black(
            &mut board,
            &mut sym,
            book,
            patch_book,
            vct_cfg,
            &mut vct,
            &mut verified_black,
            &mut vct_verified,
            &mut report,
            &mut path,
            0,
            false,
        )?;
    } else {
        verify_white(
            &mut board,
            &mut sym,
            book,
            patch_book,
            vct_cfg,
            &mut vct,
            &mut verified_black,
            &mut vct_verified,
            &mut report,
            &mut path,
            0,
        )?;
    }

    report.unique_black_nodes = verified_black.len();
    report.elapsed = start.elapsed();
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn verify_black(
    board: &mut FastBoard,
    sym: &mut SymHashTracker,
    book: &WinningBook,
    patch_book: &mut Option<&mut WinningBook>,
    vct_cfg: VctConfig,
    vct: &mut VctSolver,
    verified_black: &mut FastHashSet<u128>,
    vct_verified: &mut FastHashSet<u128>,
    report: &mut VerifyReport,
    path: &mut Vec<usize>,
    ply: usize,
    in_vct_follow: bool,
) -> Result<(), String> {
    if ply > report.max_ply {
        report.max_ply = ply;
    }

    let (canon_key, canon_sym) = sym.canonical();
    if verified_black.contains(&canon_key) || (in_vct_follow && vct_verified.contains(&canon_key)) {
        return Ok(());
    }

    // Verify an explicit root choice even when a different move wins instantly.
    let explicit_root = ply == 0 && book.lookup_oriented(canon_key, canon_sym).is_some();
    // 1. Immediate five-in-a-row win.
    if !explicit_root && board.p4_count(FE_BLACK, Pattern4::AFive) > 0 {
        if !in_vct_follow {
            report.immediate_wins += 1;
            verified_black.insert(canon_key);
        }
        return Ok(());
    }

    // 2. Immediate open-four win (when White has no AFive).
    if !explicit_root
        && board.p4_count(FE_WHITE, Pattern4::AFive) == 0
        && board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0
    {
        if !in_vct_follow {
            report.immediate_wins += 1;
            verified_black.insert(canon_key);
        }
        return Ok(());
    }

    // 3. Book lookup (or previously patched entry) takes priority over VCT at runtime!
    let book_mv = book.lookup_oriented(canon_key, canon_sym).or_else(|| {
        patch_book
            .as_deref()
            .and_then(|pb| pb.lookup_oriented(canon_key, canon_sym))
    });
    if let Some(mv) = book_mv {
        if mv >= BOARD_AREA || !board.is_empty(mv) {
            return Err(format!(
                "VERIFY FAIL: illegal book move {} at path {:?}",
                format_coord(mv),
                format_path(path)
            ));
        }
        report.book_hits += 1;
        if board.pattern4(mv, FE_BLACK) == Pattern4::AFive {
            report.immediate_wins += 1;
            verified_black.insert(canon_key);
            return Ok(());
        }
        board.play(mv);
        sym.play(FE_BLACK, mv);
        path.push(mv);
        let res = verify_white(
            board,
            sym,
            book,
            patch_book,
            vct_cfg,
            vct,
            verified_black,
            vct_verified,
            report,
            path,
            ply + 1,
        );
        path.pop();
        sym.undo(FE_BLACK, mv);
        board.undo();
        res?;
        verified_black.insert(canon_key);
        return Ok(());
    }

    // 4. Deterministic VCT leaf proof: follow the actual runtime move and verify
    //    every White defence in case a subsequent Black node hits a bad book entry!
    let out = vct.solve_vct_with_sym(board, sym, vct_cfg, false);
    if let Some(mv) = out.winning_move {
        if mv >= BOARD_AREA || !board.is_empty(mv) {
            return Err(format!(
                "VERIFY FAIL: illegal VCT move {} at path {:?}",
                format_coord(mv),
                format_path(path)
            ));
        }
        if !in_vct_follow {
            report.vct_leaf_wins += 1;
        }
        board.play(mv);
        sym.play(FE_BLACK, mv);
        path.push(mv);
        let res = verify_white_after_vct(
            board,
            sym,
            book,
            patch_book,
            vct_cfg,
            vct,
            verified_black,
            vct_verified,
            report,
            path,
            ply + 1,
        );
        path.pop();
        sym.undo(FE_BLACK, mv);
        board.undo();
        res?;
        if in_vct_follow {
            if vct_verified.len() >= 2_000_000 {
                vct_verified.clear();
            }
            vct_verified.insert(canon_key);
        } else {
            verified_black.insert(canon_key);
        }
        return Ok(());
    }

    // 5. Optional sealing mode: if VCT aborted on node_limit, prove with unbounded VCT
    //    and materialize the first winning move into `patch_book`, then verify all White replies!
    if out.aborted && patch_book.is_some() {
        let unbounded = VctConfig {
            max_threats: vct_cfg.max_threats,
            max_attack_moves: vct_cfg.max_attack_moves,
            node_limit: 0,
        };
        if let Some(mv) = vct
            .solve_vct_with_sym(board, sym, unbounded, false)
            .winning_move
        {
            if let Some(pb) = patch_book.as_deref_mut() {
                pb.insert_oriented(canon_key, canon_sym, mv);
            }
            report.book_hits += 1;
            board.play(mv);
            sym.play(FE_BLACK, mv);
            path.push(mv);
            let res = verify_white(
                board,
                sym,
                book,
                patch_book,
                vct_cfg,
                vct,
                verified_black,
                vct_verified,
                report,
                path,
                ply + 1,
            );
            path.pop();
            sym.undo(FE_BLACK, mv);
            board.undo();
            res?;
            verified_black.insert(canon_key);
            return Ok(());
        }
    }

    Err(format!(
        "VERIFY FAIL: unproven Black position at ply {ply}, path {:?} (vct_aborted={})",
        format_path(path),
        out.aborted
    ))
}

#[allow(clippy::too_many_arguments)]
fn verify_white(
    board: &mut FastBoard,
    sym: &mut SymHashTracker,
    book: &WinningBook,
    patch_book: &mut Option<&mut WinningBook>,
    vct_cfg: VctConfig,
    vct: &mut VctSolver,
    verified_black: &mut FastHashSet<u128>,
    vct_verified: &mut FastHashSet<u128>,
    report: &mut VerifyReport,
    path: &mut Vec<usize>,
    ply: usize,
) -> Result<(), String> {
    if board.moves_left() == 0 {
        return Err(format!(
            "VERIFY FAIL: board is full (draw) at path {:?}",
            format_path(path)
        ));
    }

    // White wins immediately -> failure!
    if board.p4_count(FE_WHITE, Pattern4::AFive) > 0 {
        return Err(format!(
            "VERIFY FAIL: White has immediate AFive at path {:?}",
            format_path(path)
        ));
    }

    // Black has >= 2 five threats -> White cannot block both -> Black wins!
    let black_fives = board.p4_count(FE_BLACK, Pattern4::AFive);
    if black_fives >= 2 {
        return Ok(());
    }

    // Black has exactly 1 five threat -> White's ONLY non-losing move is blocking it.
    if black_fives == 1 {
        let block = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
        report.white_branches_checked += 1;
        board.play(block);
        sym.play(FE_WHITE, block);
        path.push(block);
        let res = verify_black(
            board,
            sym,
            book,
            patch_book,
            vct_cfg,
            vct,
            verified_black,
            vct_verified,
            report,
            path,
            ply + 1,
            false,
        );
        path.pop();
        sym.undo(FE_WHITE, block);
        board.undo();
        return res;
    }

    // No Black AFive: if White has BFlex4, White wins immediately -> failure!
    if board.p4_count(FE_WHITE, Pattern4::BFlex4) > 0 {
        return Err(format!(
            "VERIFY FAIL: White has immediate BFlex4 at path {:?}",
            format_path(path)
        ));
    }

    // Check EVERY SINGLE EMPTY SQUARE on the 15x15 board without any pruning assumption!
    let empties = *board.empty_cells();
    for w_idx in 0..4 {
        let mut w = empties.words[w_idx];
        let base = w_idx << 6;
        while w != 0 {
            let tz = w.trailing_zeros() as usize;
            w &= w - 1;
            let pos = base + tz;
            report.white_branches_checked += 1;
            board.play(pos);
            sym.play(FE_WHITE, pos);
            path.push(pos);
            let res = verify_black(
                board,
                sym,
                book,
                patch_book,
                vct_cfg,
                vct,
                verified_black,
                vct_verified,
                report,
                path,
                ply + 1,
                false,
            );
            path.pop();
            sym.undo(FE_WHITE, pos);
            board.undo();
            res?;
        }
    }

    Ok(())
}

/// Verify all non-losing White defences after Black plays a VCT threat move so
/// any subsequent book override inside the VCT tree is verified with runtime priority.
#[allow(clippy::too_many_arguments)]
fn verify_white_after_vct(
    board: &mut FastBoard,
    sym: &mut SymHashTracker,
    book: &WinningBook,
    patch_book: &mut Option<&mut WinningBook>,
    vct_cfg: VctConfig,
    vct: &mut VctSolver,
    verified_black: &mut FastHashSet<u128>,
    vct_verified: &mut FastHashSet<u128>,
    report: &mut VerifyReport,
    path: &mut Vec<usize>,
    ply: usize,
) -> Result<(), String> {
    if board.moves_left() == 0 {
        return Err(format!(
            "VERIFY FAIL: board is full (draw) inside VCT continuation at path {:?}",
            format_path(path)
        ));
    }
    if board.p4_count(FE_WHITE, Pattern4::AFive) > 0 {
        return Err(format!(
            "VERIFY FAIL: White has immediate AFive after VCT move at path {:?}",
            format_path(path)
        ));
    }
    let black_fives = board.p4_count(FE_BLACK, Pattern4::AFive);
    if black_fives >= 2 {
        return Ok(());
    }
    if black_fives == 1 {
        let block = find_p4_pos(board, FE_BLACK, Pattern4::AFive) as usize;
        board.play(block);
        sym.play(FE_WHITE, block);
        path.push(block);
        let res = verify_black(
            board,
            sym,
            book,
            patch_book,
            vct_cfg,
            vct,
            verified_black,
            vct_verified,
            report,
            path,
            ply + 1,
            true,
        );
        path.pop();
        sym.undo(FE_WHITE, block);
        board.undo();
        return res;
    }
    if board.p4_count(FE_WHITE, Pattern4::BFlex4) > 0 {
        return Err(format!(
            "VERIFY FAIL: White has immediate BFlex4 after VCT move at path {:?}",
            format_path(path)
        ));
    }
    if board.p4_count(FE_BLACK, Pattern4::BFlex4) > 0 {
        let mut defs = [0_u16; BOARD_AREA];
        let def_len = generate_complete_flex4_defences(board, FE_BLACK, FE_WHITE, &mut defs);
        for &mv in &defs[..def_len] {
            let pos = mv as usize;
            board.play(pos);
            sym.play(FE_WHITE, pos);
            path.push(pos);
            let res = verify_black(
                board,
                sym,
                book,
                patch_book,
                vct_cfg,
                vct,
                verified_black,
                vct_verified,
                report,
                path,
                ply + 1,
                true,
            );
            path.pop();
            sym.undo(FE_WHITE, pos);
            board.undo();
            res?;
        }
        return Ok(());
    }

    verify_white(
        board,
        sym,
        book,
        patch_book,
        vct_cfg,
        vct,
        verified_black,
        vct_verified,
        report,
        path,
        ply,
    )
}

fn format_path(path: &[usize]) -> Vec<String> {
    path.iter().map(|&p| format_coord(p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast_engine::board::CandRange;
    use crate::freestyle_solver::symmetry::parse_coord;

    #[test]
    fn imported_terminal_positions_and_losing_explicit_roots_are_rejected() {
        let mut board = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        for coord in ["H8", "A1", "I8", "B1", "J8", "C1", "K8", "D1"] {
            board.play(parse_coord(coord).unwrap());
        }
        let mut book = WinningBook::new(5);
        let (key, sym) = crate::freestyle_solver::symmetry::canonical_key_from_board(&board);
        book.insert_oriented(key, sym, parse_coord("O15").unwrap());
        let cfg = VctConfig::default();
        assert!(verify_winning_book(&board, &book, cfg).is_err());
        let mut solver = FreestyleDfpnSolver::new(DfpnConfig::default(), None);
        assert!(solver.prove(&mut board).proven);
        board.play(parse_coord("L8").unwrap());
        assert!(solver.prove(&mut board).invalid_position.is_some());
        assert!(solver.prove_pass_split(&mut board, cfg).is_err());
        board.undo();
        board.play(parse_coord("A3").unwrap());
        board.play(parse_coord("E1").unwrap());
        let result = solver.prove(&mut board);
        assert!(result.invalid_position.is_some() && !result.proven && !result.disproven);
        assert!(solver.extract_winning_book(&mut board, cfg).is_err());
        assert!(verify_winning_book(&board, &book, cfg).is_err());
    }

    #[test]
    fn dfpn_proves_and_full_board_verifies_tactical_freestyle_position() {
        // Center triangle Black (H8, I9, I7) vs scattered White (A1, A3, A5):
        // Use a tiny `leaf_vct` (`max_threats=1`) so DFPN must actually expand
        // multiple plies and perform full-board completeness sealing, then verify
        // 100% soundness across all 225 squares with the independent Verifier!
        let mut fb = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        for coord in ["H8", "A1", "I9", "A3", "I7", "A5"] {
            fb.play(parse_coord(coord).unwrap());
        }

        let cfg = DfpnConfig {
            leaf_vct: VctConfig {
                max_threats: 1,
                max_attack_moves: 10,
                node_limit: 5_000,
            },
            seal_vct: VctConfig {
                max_threats: 3,
                max_attack_moves: 14,
                node_limit: 20_000,
            },
            black_width: 8,
            force_root_move: None,
            max_ply: 10,
            max_nodes: 50_000,
            time_limit: Some(Duration::from_secs(10)),
            max_tt_entries: 200_000,
            progress_interval_nodes: 0,
        };

        let mut solver = FreestyleDfpnSolver::new(cfg, None);
        let res = solver.prove(&mut fb);
        assert!(res.vct_wins <= res.vct_calls);
        assert!(
            res.proven,
            "expected Black forced win in Huayue H8-H9-I9-G9-G7-F6, got {res:?}"
        );

        let book = solver
            .extract_winning_book(&mut fb, cfg.seal_vct)
            .expect("book extraction must succeed");
        let report = verify_winning_book(&fb, &book, cfg.seal_vct)
            .expect("independent full-board verifier must pass 100%");
        assert!(report.unique_black_nodes > 0);
        // Verify runtime selector returns a valid winning move.
        let mut rt_vct = VctSolver::new(1 << 16);
        let chosen = book.choose_winning_move(&mut fb, &mut rt_vct, 50_000);
        assert!(chosen.is_some());
    }

    #[test]
    fn verify_winning_book_rejects_full_board_draw() {
        use crate::board::Board;
        use crate::constants::{BOARD_SIZE, EMPTY};
        use crate::freestyle_solver::symmetry::canonical_key_from_board;
        use crate::types::Move;

        let target = 14 * BOARD_SIZE + 13; // (13, 14)
        let mut black_moves = Vec::new();
        let mut white_moves = Vec::new();
        for y in 0..BOARD_SIZE {
            for x in 0..BOARD_SIZE {
                let pos = y * BOARD_SIZE + x;
                if pos == target {
                    continue;
                }
                if ((x / 2) + y) % 2 == 0 {
                    black_moves.push(pos);
                } else {
                    white_moves.push(pos);
                }
            }
        }
        assert_eq!(black_moves.len(), 112);
        assert_eq!(white_moves.len(), 112);

        let mut fb = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        let mut legacy = Board::new();
        for i in 0..112 {
            let bpos = black_moves[i];
            fb.play(bpos);
            legacy
                .play(bpos as Move, Some(crate::constants::BLACK))
                .unwrap();
            let wpos = white_moves[i];
            fb.play(wpos);
            legacy
                .play(wpos as Move, Some(crate::constants::WHITE))
                .unwrap();
        }
        assert_eq!(fb.moves_left(), 1);
        assert_eq!(fb.side_to_move(), FE_BLACK);
        assert_eq!(legacy.winner(), EMPTY);

        // Playing the 225th stone produces a draw, not a Black win.
        let mut legacy_after = legacy.clone();
        legacy_after
            .play(target as Move, Some(crate::constants::BLACK))
            .unwrap();
        assert_eq!(legacy_after.winner(), EMPTY);
        assert!(legacy_after.is_draw());

        let mut book = WinningBook::new(5);
        let (ckey, csym) = canonical_key_from_board(&fb);
        book.insert_oriented(ckey, csym, target);

        let err = verify_winning_book(&fb, &book, VctConfig::default())
            .expect_err("224-ply board leading to a full-board draw must fail verification");
        assert!(
            err.contains("full") || err.contains("draw"),
            "unexpected verifier error: {err}"
        );
    }

    #[test]
    fn verify_winning_book_rejects_bad_book_override_inside_vct_continuation() {
        let mut fb = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        for coord in ["H8", "H9", "I9", "A1", "I7", "A3"] {
            fb.play(parse_coord(coord).unwrap());
        }

        let cfg = VctConfig {
            max_threats: 3,
            max_attack_moves: 12,
            node_limit: 20_000,
        };

        // Empty book relies purely on VCT and succeeds.
        let clean_book = WinningBook::new(3);
        verify_winning_book(&fb, &clean_book, cfg)
            .expect("pure VCT position without book override should verify");

        // Follow runtime VCT's first move and a White defence to reach a child Black node P1.
        let mut probe_vct = VctSolver::new(1 << 16);
        let mv1 = probe_vct
            .solve_vct(&mut fb, cfg, false)
            .winning_move
            .expect("Huayue move 5 has VCT win");
        let mut p1 = fb.clone();
        p1.play(mv1);
        let w1 = if p1.p4_count(FE_BLACK, Pattern4::AFive) == 1 {
            find_p4_pos(&p1, FE_BLACK, Pattern4::AFive) as usize
        } else {
            let mut defs = [0_u16; BOARD_AREA];
            let n = generate_complete_flex4_defences(&mut p1, FE_BLACK, FE_WHITE, &mut defs);
            assert!(n > 0);
            defs[0] as usize
        };
        p1.play(w1);
        assert_eq!(p1.p4_count(FE_BLACK, Pattern4::AFive), 0);
        assert_eq!(p1.p4_count(FE_BLACK, Pattern4::BFlex4), 0);

        // Insert a terrible distant book move (14, 14) at P1 that breaks the VCT win!
        let mut bad_book = WinningBook::new(3);
        let (ckey, csym) = crate::freestyle_solver::symmetry::canonical_key_from_board(&p1);
        let losing_mv = parse_coord("O15").unwrap();
        assert!(p1.is_empty(losing_mv));
        bad_book.insert_oriented(ckey, csym, losing_mv);

        verify_winning_book(&fb, &bad_book, cfg)
            .expect_err("verifier must reject bad book override reached inside VCT continuation");

        // Every rotated/reflected orientation of the same board must also be rejected consistently.
        for s in 1..8 {
            let mut rot_fb = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
            for coord in ["H8", "H9", "I9", "A1", "I7", "A3"] {
                let p = parse_coord(coord).unwrap();
                rot_fb.play(crate::freestyle_solver::symmetry::transform_pos(p, s));
            }
            verify_winning_book(&rot_fb, &bad_book, cfg).expect_err(
                "verifier must reject bad book override across all D4 rotations/reflections",
            );
        }
    }
}
