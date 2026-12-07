//! Mathematically sound, fast Freestyle 15x15 VCF (Victory by Continuous Fours)
//! and VCT (Victory by Continuous Threats) solver built on `FastBoard`.
//!
//! Soundness guarantee:
//! - At every defender (AND) node, every legal defence capable of preventing
//!   immediate loss is checked (unique five-block, all defender four-counters,
//!   and every cell within +/-4 along the 4 lines through an attacker `BFlex4`
//!   square that actually eliminates all attacker `BFlex4` threats).
//! - Any search cutoff (depth limit or node budget) conservatively returns
//!   `None` (unproven), never a false win.

use crate::constants::BOARD_AREA;
use crate::fast_engine::board::{step_pos, Bitboard225, FastBoard, NONE_MOVE};
use crate::fast_engine::movegen::find_p4_pos;
use crate::fast_engine::pattern::Pattern4;
use crate::freestyle_solver::symmetry::{
    inverse_transform_pos, transform_pos, FastBuildHasher, FastHashMap, SymHashTracker,
};
use crate::rules::RuleSet;

/// Configuration bounds for a Freestyle VCT query.
#[derive(Clone, Copy, Debug)]
pub struct VctConfig {
    /// Maximum number of non-four threat moves (open threes) allowed for attacker.
    pub max_threats: u8,
    /// Maximum total attacker moves (fours + threes) along a single line.
    pub max_attack_moves: u8,
    /// Hard node budget per VCT call (0 = unlimited).
    pub node_limit: u64,
}

impl Default for VctConfig {
    fn default() -> Self {
        Self {
            max_threats: 5,
            max_attack_moves: 18,
            node_limit: 50_000,
        }
    }
}

/// Outcome of a VCT query.
#[derive(Clone, Debug)]
pub struct VctOutcome {
    /// Winning first move for attacker, if proven.
    pub winning_move: Option<usize>,
    /// Nodes visited in this query.
    pub nodes: u64,
    /// Whether the query hit its node budget before finishing.
    pub aborted: bool,
    /// Union of attacker threat moves + +/-4 line neighborhood cells touched
    /// along the winning proof (used as a high-priority defence filter when
    /// running Pass-VCT at White AND nodes).
    pub relevant_cells: Bitboard225,
}

#[derive(Clone, Copy, Debug)]
enum TtEntry {
    /// Proven win; stores winning move in canonical coordinates together with
    /// the exact `(req_threats, req_attack)` budget required along the proof,
    /// plus any proven lower-threat failure bounds.
    Win {
        mv: u8,
        req_threats: u8,
        req_attack: u8,
        fail_threats: i8,
        fail_attack: u8,
        exact_min_max_attack: u8,
    },
    /// Failed to prove with at least `(max_threats, max_attack_moves)`.
    Fail { max_threats: u8, max_attack: u8 },
}

/// Reusable VCT/VCF solver with an internal symmetry-folded transposition table.
pub struct VctSolver {
    tt: FastHashMap<u128, TtEntry>,
    max_tt_entries: usize,
    nodes: u64,
    node_limit: u64,
    deadline: Option<std::time::Instant>,
    aborted: bool,
}

impl VctSolver {
    pub fn new(max_tt_entries: usize) -> Self {
        Self {
            tt: FastHashMap::with_capacity_and_hasher(
                max_tt_entries.min(1 << 18),
                FastBuildHasher::default(),
            ),
            max_tt_entries,
            nodes: 0,
            node_limit: 0,
            deadline: None,
            aborted: false,
        }
    }

    pub fn set_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.deadline = deadline;
    }

    pub fn clear_tt(&mut self) {
        self.tt.clear();
    }

    /// Solve pure Freestyle VCF for `board.side_to_move()`.
    pub fn solve_vcf(
        &mut self,
        board: &mut FastBoard,
        max_fours: u8,
        node_limit: u64,
    ) -> VctOutcome {
        self.solve_vct(
            board,
            VctConfig {
                max_threats: 0,
                max_attack_moves: max_fours,
                node_limit,
            },
            false,
        )
    }

    /// Solve Freestyle VCT for `board.side_to_move()`, reusing an existing `SymHashTracker`.
    pub fn solve_vct_with_sym(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        cfg: VctConfig,
        collect_relevant: bool,
    ) -> VctOutcome {
        debug_assert_eq!(board.rule(), RuleSet::Freestyle);
        self.nodes = 0;
        self.node_limit = cfg.node_limit;
        self.aborted = false;

        let att = board.side_to_move();
        // Fast O(1) pre-check: if attacker has no five, open-four, four, or open-three
        // anywhere on the board, VCT cannot possibly start.
        if !has_any_vct_threat(board, att) {
            return VctOutcome {
                winning_move: None,
                nodes: 0,
                aborted: false,
                relevant_cells: Bitboard225::empty(),
            };
        }

        if self.tt.len() > self.max_tt_entries {
            self.tt.clear();
        }

        let (root_key, root_sym) = sym.canonical();
        if !collect_relevant {
            if let Some(&TtEntry::Win {
                mv: cmv,
                req_threats,
                req_attack,
                exact_min_max_attack,
                ..
            }) = self.tt.get(&root_key)
            {
                if exact_min_max_attack != 0
                    && exact_min_max_attack == cfg.max_attack_moves
                    && req_threats <= cfg.max_threats
                    && req_attack <= cfg.max_attack_moves
                {
                    let actual = inverse_transform_pos(cmv as usize, root_sym);
                    if actual < BOARD_AREA && board.is_empty(actual) {
                        return VctOutcome {
                            winning_move: Some(actual),
                            nodes: 1,
                            aborted: false,
                            relevant_cells: Bitboard225::empty(),
                        };
                    }
                }
            }
        }

        let mut relevant = Bitboard225::empty();

        // Try fast pure VCF first whenever threats > 0 so short four-wins are found immediately.
        if cfg.max_threats > 0 {
            let mut hit_attack_limit = false;
            if let Some((mv, _, ua)) = self.vct_or(
                board,
                sym,
                0,
                cfg.max_attack_moves,
                collect_relevant,
                &mut relevant,
                &mut hit_attack_limit,
            ) {
                if !self.aborted && !collect_relevant {
                    self.store_root_exact_win(
                        root_key,
                        transform_pos(mv, root_sym) as u8,
                        0,
                        ua,
                        cfg.max_attack_moves,
                    );
                }
                return VctOutcome {
                    winning_move: Some(mv),
                    nodes: self.nodes,
                    aborted: self.aborted,
                    relevant_cells: relevant,
                };
            }
            if self.aborted {
                return VctOutcome {
                    winning_move: None,
                    nodes: self.nodes,
                    aborted: true,
                    relevant_cells: relevant,
                };
            }
            relevant = Bitboard225::empty();
        }

        // Iterative deepening over threat budget (1..=max_threats) finds the shortest VCT first.
        let mut winning_move = None;
        let start_t = if cfg.max_threats == 0 { 0 } else { 1 };
        for t in start_t..=cfg.max_threats {
            relevant = Bitboard225::empty();
            let mut hit_attack_limit = false;
            if let Some((mv, _, ua)) = self.vct_or(
                board,
                sym,
                t,
                cfg.max_attack_moves,
                collect_relevant,
                &mut relevant,
                &mut hit_attack_limit,
            ) {
                if !self.aborted && !collect_relevant {
                    self.store_root_exact_win(
                        root_key,
                        transform_pos(mv, root_sym) as u8,
                        t,
                        ua,
                        cfg.max_attack_moves,
                    );
                }
                winning_move = Some(mv);
                break;
            }
            if self.aborted {
                break;
            }
        }

        VctOutcome {
            winning_move,
            nodes: self.nodes,
            aborted: self.aborted,
            relevant_cells: relevant,
        }
    }

    /// Solve Freestyle VCT for `board.side_to_move()`.
    ///
    /// When `collect_relevant` is `true`, populates `relevant_cells` with the
    /// union of all cells that can affect any attacker move in the discovered
    /// proof tree (note: skips TT Win shortcuts while collecting so the entire
    /// proof footprint is recorded).
    pub fn solve_vct(
        &mut self,
        board: &mut FastBoard,
        cfg: VctConfig,
        collect_relevant: bool,
    ) -> VctOutcome {
        let mut sym = SymHashTracker::from_board(board);
        self.solve_vct_with_sym(board, &mut sym, cfg, collect_relevant)
    }

    #[inline]
    fn bump_node(&mut self) -> bool {
        self.nodes += 1;
        if self.node_limit != 0 && self.nodes >= self.node_limit {
            self.aborted = true;
            return true;
        }
        if let Some(deadline) = self.deadline {
            if (self.nodes == 1 || (self.nodes & 63) == 0) && std::time::Instant::now() >= deadline
            {
                self.aborted = true;
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn vct_or(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        rem_threats: u8,
        rem_attack: u8,
        collect_relevant: bool,
        relevant: &mut Bitboard225,
        hit_attack_limit: &mut bool,
    ) -> Option<(usize, u8, u8)> {
        if self.aborted || self.bump_node() {
            return None;
        }

        let att = board.side_to_move();
        let def = att ^ 1;

        // 1. Immediate five-in-a-row win.
        if board.p4_count(att, Pattern4::AFive) > 0 {
            let pos = find_p4_pos(board, att, Pattern4::AFive) as usize;
            if pos < BOARD_AREA {
                if collect_relevant {
                    mark_active_threat_lines(board, pos, att, relevant);
                }
                return Some((pos, 0, 0));
            }
        }

        // 2. Must defend opponent's immediate five threat (defender counter-four).
        let def_five_cnt = board.p4_count(def, Pattern4::AFive);
        if def_five_cnt > 0 {
            if def_five_cnt >= 2 {
                return None;
            }
            if rem_attack == 0 {
                *hit_attack_limit = true;
                return None;
            }
            let block = find_p4_pos(board, def, Pattern4::AFive) as usize;
            if block >= BOARD_AREA {
                return None;
            }
            let p4 = board.pattern4(block, att);
            // Only continue VCT if the forced block itself creates a threat.
            if p4 == Pattern4::BFlex4 {
                // Playing `block` blocks defender's only five and simultaneously
                // creates an open four for attacker!
                board.play(block);
                let def_still_five = board.p4_count(def, Pattern4::AFive) > 0;
                let att_fives = board.p4_count(att, Pattern4::AFive);
                board.undo();
                if !def_still_five && att_fives >= 2 {
                    if collect_relevant {
                        mark_active_threat_lines(board, block, att, relevant);
                    }
                    return Some((block, 0, 1));
                }
            }
            let is_four = p4 >= Pattern4::EBlock4;
            let is_three = !is_four && p4 >= Pattern4::HFlex3;
            if !is_four && (!is_three || rem_threats == 0) {
                return None;
            }
            let threat_cost = u8::from(!is_four);
            let next_threats = rem_threats - threat_cost;
            let mut sub_rel = Bitboard225::empty();
            let mut child_hit = false;
            board.play(block);
            sym.play(att, block);
            let sub = self.vct_and(
                board,
                sym,
                next_threats,
                rem_attack - 1,
                collect_relevant,
                &mut sub_rel,
                &mut child_hit,
            );
            sym.undo(att, block);
            board.undo();
            if let Some((ut, ua)) = sub {
                if collect_relevant {
                    mark_active_threat_lines(board, block, att, relevant);
                    or_bitboard(relevant, &sub_rel);
                }
                return Some((block, ut.saturating_add(threat_cost), ua.saturating_add(1)));
            }
            if child_hit {
                *hit_attack_limit = true;
            }
            return None;
        }

        // 3. Immediate open-four win (defender has no AFive).
        if board.p4_count(att, Pattern4::BFlex4) > 0 {
            let pos = find_p4_pos(board, att, Pattern4::BFlex4) as usize;
            if pos < BOARD_AREA {
                if collect_relevant {
                    mark_active_threat_lines(board, pos, att, relevant);
                }
                return Some((pos, 0, 0));
            }
        }

        if rem_attack == 0 {
            *hit_attack_limit = true;
            return None;
        }

        // TT probe (strictly respects exact `(req_threats, req_attack)` budget!).
        let (canon_key, canon_sym) = sym.canonical();
        if let Some(&entry) = self.tt.get(&canon_key) {
            match entry {
                TtEntry::Win {
                    mv: cmv,
                    req_threats,
                    req_attack,
                    fail_threats,
                    fail_attack,
                    ..
                } => {
                    if !collect_relevant && req_threats <= rem_threats && req_attack <= rem_attack {
                        let actual = inverse_transform_pos(cmv as usize, canon_sym);
                        if actual < BOARD_AREA && board.is_empty(actual) {
                            return Some((actual, req_threats, req_attack));
                        }
                    }
                    if (rem_threats as i8) <= fail_threats && rem_attack <= fail_attack {
                        if fail_attack < u8::MAX {
                            *hit_attack_limit = true;
                        }
                        return None;
                    }
                }
                TtEntry::Fail {
                    max_threats: ft,
                    max_attack: fa,
                } => {
                    if ft >= rem_threats && fa >= rem_attack {
                        if fa < u8::MAX {
                            *hit_attack_limit = true;
                        }
                        return None;
                    }
                }
            }
        }

        // If defender has an open three (`BFlex4` next move), attacker MUST play a four!
        let def_has_open_three = board.p4_count(def, Pattern4::BFlex4) > 0;
        let allow_threes = rem_threats > 0 && !def_has_open_three;

        // Gather candidate threat moves (fours first, then threes), sorted by tactical strength
        // and canonical coordinate so cold VCT move selection is invariant under all 8 D4 symmetries.
        let mut moves: [(u16, u8, u16); BOARD_AREA] = [(0, 0, 0); BOARD_AREA];
        let mut mlen = 0_usize;

        let cands = board.empty_candidates();
        for w_idx in 0..4 {
            let mut w = cands.words[w_idx];
            let base = w_idx << 6;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                w &= w - 1;
                let pos = base + tz;
                let p4 = board.pattern4(pos, att);
                let prio = if p4 >= Pattern4::EBlock4 {
                    // CBlock4Flex3 (11) > DBlock4Plus (10) > EBlock4 (9)
                    100 + (p4 as u8)
                } else if allow_threes && p4 >= Pattern4::HFlex3 {
                    // FFlex3x2 (8) > GFlex3Plus (7) > HFlex3 (6)
                    50 + (p4 as u8)
                } else {
                    continue;
                };
                moves[mlen] = (pos as u16, prio, transform_pos(pos, canon_sym) as u16);
                mlen += 1;
            }
        }

        if mlen == 0 {
            self.store_fail(canon_key, rem_threats, u8::MAX);
            return None;
        }

        moves[..mlen].sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

        let mut or_hit_attack = false;
        for i in 0..mlen {
            let pos = moves[i].0 as usize;
            let is_four = moves[i].1 >= 100;
            let threat_cost = u8::from(!is_four);
            let next_threats = rem_threats - threat_cost;

            let mut sub_rel = Bitboard225::empty();
            let mut child_hit = false;
            board.play(pos);
            sym.play(att, pos);
            let sub = self.vct_and(
                board,
                sym,
                next_threats,
                rem_attack - 1,
                collect_relevant,
                &mut sub_rel,
                &mut child_hit,
            );
            sym.undo(att, pos);
            board.undo();

            if let Some((ut, ua)) = sub {
                let total_t = ut.saturating_add(threat_cost);
                let total_a = ua.saturating_add(1);
                if collect_relevant {
                    mark_active_threat_lines(board, pos, att, relevant);
                    or_bitboard(relevant, &sub_rel);
                }
                let cmv = transform_pos(pos, canon_sym) as u8;
                self.store_win(canon_key, cmv, total_t, total_a);
                return Some((pos, total_t, total_a));
            }
            if self.aborted {
                return None;
            }
            or_hit_attack |= child_hit;
        }

        if !self.aborted {
            let eff_attack = if or_hit_attack { rem_attack } else { u8::MAX };
            self.store_fail(canon_key, rem_threats, eff_attack);
        }
        if or_hit_attack {
            *hit_attack_limit = true;
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn vct_and(
        &mut self,
        board: &mut FastBoard,
        sym: &mut SymHashTracker,
        rem_threats: u8,
        rem_attack: u8,
        collect_relevant: bool,
        relevant: &mut Bitboard225,
        hit_attack_limit: &mut bool,
    ) -> Option<(u8, u8)> {
        if self.aborted || self.bump_node() {
            return None;
        }

        let def = board.side_to_move();
        let att = def ^ 1;

        // 1. If defender already has a five-in-a-row, attacker loses!
        if board.p4_count(def, Pattern4::AFive) > 0 {
            return None;
        }

        // 2. Attacker has one or more immediate five-in-a-row threats (from a four).
        let att_fives = board.p4_count(att, Pattern4::AFive);
        if att_fives > 0 {
            if att_fives >= 2 {
                // Double-four / straight-four: defender cannot block both!
                return Some((0, 0));
            }
            let block = find_p4_pos(board, att, Pattern4::AFive) as usize;
            if block >= BOARD_AREA {
                return None;
            }
            if collect_relevant {
                relevant.set(block);
            }
            board.play(block);
            sym.play(def, block);
            let res = self
                .vct_or(
                    board,
                    sym,
                    rem_threats,
                    rem_attack,
                    collect_relevant,
                    relevant,
                    hit_attack_limit,
                )
                .map(|(_, ut, ua)| (ut, ua));
            sym.undo(def, block);
            board.undo();
            return res;
        }

        // 3. No attacker AFive: if defender has an open-four move, defender wins immediately!
        if board.p4_count(def, Pattern4::BFlex4) > 0 {
            return None;
        }

        // 4. Attacker must have at least one BFlex4 threat (open three).
        if board.p4_count(att, Pattern4::BFlex4) == 0 {
            return None;
        }

        // Sound, mathematically complete defence set against attacker's BFlex4.
        let mut defences = [0_u16; BOARD_AREA];
        let def_len = generate_complete_flex4_defences(board, att, def, &mut defences);

        if def_len == 0 {
            // Double open-three (or unstoppable open-three with no defender four counter):
            // every legal defender move still leaves attacker with a BFlex4 win!
            return Some((0, 0));
        }

        let mut max_ut = 0_u8;
        let mut max_ua = 0_u8;

        // Try defender four-counters and strong defences first to fail fast on refutations.
        for &mv in &defences[..def_len] {
            let pos = mv as usize;
            if collect_relevant {
                relevant.set(pos);
            }
            let mut child_hit = false;
            board.play(pos);
            sym.play(def, pos);
            let sub = self.vct_or(
                board,
                sym,
                rem_threats,
                rem_attack,
                collect_relevant,
                relevant,
                &mut child_hit,
            );
            sym.undo(def, pos);
            board.undo();
            let Some((_, ut, ua)) = sub else {
                if child_hit {
                    *hit_attack_limit = true;
                }
                return None;
            };
            max_ut = max_ut.max(ut);
            max_ua = max_ua.max(ua);
            if self.aborted {
                return None;
            }
        }

        Some((max_ut, max_ua))
    }

    #[inline]
    fn store_win(&mut self, canon_key: u128, cmv: u8, req_threats: u8, req_attack: u8) {
        match self.tt.get_mut(&canon_key) {
            Some(TtEntry::Win {
                mv,
                req_threats: old_t,
                req_attack: old_a,
                exact_min_max_attack,
                ..
            }) => {
                if (req_threats, req_attack) < (*old_t, *old_a) {
                    *mv = cmv;
                    *old_t = req_threats;
                    *old_a = req_attack;
                    *exact_min_max_attack = 0;
                }
            }
            Some(TtEntry::Fail {
                max_threats,
                max_attack,
            }) => {
                let ft = *max_threats as i8;
                let fa = *max_attack;
                self.tt.insert(
                    canon_key,
                    TtEntry::Win {
                        mv: cmv,
                        req_threats,
                        req_attack,
                        fail_threats: ft,
                        fail_attack: fa,
                        exact_min_max_attack: 0,
                    },
                );
            }
            None => {
                self.tt.insert(
                    canon_key,
                    TtEntry::Win {
                        mv: cmv,
                        req_threats,
                        req_attack,
                        fail_threats: -1,
                        fail_attack: 0,
                        exact_min_max_attack: 0,
                    },
                );
            }
        }
    }

    #[inline]
    fn store_root_exact_win(
        &mut self,
        canon_key: u128,
        cmv: u8,
        req_threats: u8,
        req_attack: u8,
        max_attack_moves: u8,
    ) {
        let (mut ft, mut fa) = match self.tt.get(&canon_key) {
            Some(&TtEntry::Win {
                fail_threats,
                fail_attack,
                ..
            }) => (fail_threats, fail_attack),
            Some(&TtEntry::Fail {
                max_threats,
                max_attack,
            }) => (max_threats as i8, max_attack),
            None => (-1, 0),
        };
        if req_threats > 0 {
            let implied_ft = (req_threats as i8) - 1;
            if implied_ft > ft || (implied_ft == ft && max_attack_moves > fa) {
                ft = implied_ft;
                fa = max_attack_moves;
            }
        }
        self.tt.insert(
            canon_key,
            TtEntry::Win {
                mv: cmv,
                req_threats,
                req_attack,
                fail_threats: ft,
                fail_attack: fa,
                exact_min_max_attack: max_attack_moves,
            },
        );
    }

    #[inline]
    fn store_fail(&mut self, canon_key: u128, rem_threats: u8, rem_attack: u8) {
        match self.tt.get_mut(&canon_key) {
            Some(TtEntry::Win {
                fail_threats,
                fail_attack,
                ..
            }) => {
                let rt = rem_threats as i8;
                if rt > *fail_threats || (rt == *fail_threats && rem_attack > *fail_attack) {
                    *fail_threats = rt;
                    *fail_attack = rem_attack;
                }
            }
            Some(TtEntry::Fail {
                max_threats,
                max_attack,
            }) => {
                if rem_threats > *max_threats
                    || (rem_threats == *max_threats && rem_attack > *max_attack)
                {
                    *max_threats = rem_threats;
                    *max_attack = rem_attack;
                }
            }
            None => {
                self.tt.insert(
                    canon_key,
                    TtEntry::Fail {
                        max_threats: rem_threats,
                        max_attack: rem_attack,
                    },
                );
            }
        }
    }
}

/// Generate the **100% mathematically complete** set of defender moves that
/// prevent attacker from winning immediately via `BFlex4` on the next ply.
///
/// Assumes `board.side_to_move() == def`, `p4_count(def, AFive) == 0`,
/// `p4_count(att, AFive) == 0`, `p4_count(def, BFlex4) == 0`, and
/// `p4_count(att, BFlex4) > 0`.
pub fn generate_complete_flex4_defences(
    board: &mut FastBoard,
    att: usize,
    def: usize,
    out: &mut [u16; BOARD_AREA],
) -> usize {
    use crate::fast_engine::pattern::Pattern;

    let mut seen = Bitboard225::empty();
    let mut len = 0_usize;

    // 1. All defender four-counter moves (`p4(pos, def) >= EBlock4`) — O(1) skip if none!
    let has_def_four = board.p4_count(def, Pattern4::EBlock4) > 0
        || board.p4_count(def, Pattern4::DBlock4Plus) > 0
        || board.p4_count(def, Pattern4::CBlock4Flex3) > 0;
    if has_def_four {
        let cands = board.empty_candidates();
        for w_idx in 0..4 {
            let mut w = cands.words[w_idx];
            let base = w_idx << 6;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                w &= w - 1;
                let pos = base + tz;
                if board.pattern4(pos, def) >= Pattern4::EBlock4 {
                    seen.set(pos);
                    out[len] = pos as u16;
                    len += 1;
                }
            }
        }
    }

    // 2. Pick any one attacker `BFlex4` square `f4_sq`. Any non-four defender move
    // that survives MUST destroy `f4_sq`'s `BFlex4` status, so it MUST lie on
    // `f4_sq` itself or within distance 1..=4 along a direction where `f4_sq` has
    // `Pattern::F4` or `Pattern::B4`/`B4S` (since `Pattern4::BFlex4` in Freestyle
    // is either one `F4` line or two `B4/B4S` lines).
    let f4_u16 = find_p4_pos(board, att, Pattern4::BFlex4);
    if f4_u16 == NONE_MOVE || (f4_u16 as usize) >= BOARD_AREA {
        return len;
    }
    let f4_sq = f4_u16 as usize;

    let mut line_cands = [0_usize; 33];
    let mut lc_len = 0_usize;
    if board.is_empty(f4_sq) && !seen.test(f4_sq) {
        line_cands[lc_len] = f4_sq;
        lc_len += 1;
    }
    let att_bits = if att == crate::fast_engine::pattern::FE_BLACK {
        0b10
    } else {
        0b01
    };
    for dir in 0..4 {
        let pat = board.pattern(f4_sq, att, dir);
        if pat < Pattern::B4 {
            continue;
        }
        for sign in [-1_isize, 1_isize] {
            for step in 1..=4_isize {
                let Some(pos) = step_pos(f4_sq, dir, sign * step) else {
                    break;
                };
                let bits = board.cell_bits(pos);
                if bits == att_bits {
                    continue;
                } else if bits == 0b11 {
                    if !seen.test(pos) {
                        line_cands[lc_len] = pos;
                        lc_len += 1;
                    }
                } else {
                    // Blocked by defender stone: anything further cannot affect `f4_sq` on this ray.
                    break;
                }
            }
        }
    }

    // Filter to moves that actually eliminate ALL attacker `BFlex4` threats.
    for &pos in &line_cands[..lc_len] {
        if seen.test(pos) {
            continue;
        }
        board.play(pos);
        let survives = board.p4_count(att, Pattern4::BFlex4) == 0;
        board.undo();
        if survives {
            seen.set(pos);
            out[len] = pos as u16;
            len += 1;
        }
    }

    len
}

/// Mark `pos` and empty/relevant cells within +/-4 along only the active threat
/// directions (`Pattern >= F3`) for `att` at `pos`.
#[inline]
pub fn mark_active_threat_lines(board: &FastBoard, pos: usize, att: usize, bb: &mut Bitboard225) {
    use crate::fast_engine::pattern::Pattern;
    bb.set(pos);
    let att_bits = if att == crate::fast_engine::pattern::FE_BLACK {
        0b10
    } else {
        0b01
    };
    for dir in 0..4 {
        if board.pattern(pos, att, dir) < Pattern::F3 {
            continue;
        }
        for sign in [-1_isize, 1_isize] {
            for step in 1..=4_isize {
                let Some(p) = step_pos(pos, dir, sign * step) else {
                    break;
                };
                let bits = board.cell_bits(p);
                if bits == att_bits {
                    continue;
                } else if bits == 0b11 {
                    bb.set(p);
                } else {
                    break;
                }
            }
        }
    }
}

/// Mark `pos` and all squares within +/-4 along its 4 lines on `bb`.
#[inline]
pub fn mark_line_neighborhood(pos: usize, bb: &mut Bitboard225) {
    bb.set(pos);
    for dir in 0..4 {
        for sign in [-1_isize, 1_isize] {
            for step in 1..=4_isize {
                let Some(p) = step_pos(pos, dir, sign * step) else {
                    break;
                };
                bb.set(p);
            }
        }
    }
}

#[inline]
pub fn or_bitboard(dst: &mut Bitboard225, src: &Bitboard225) {
    for i in 0..4 {
        dst.words[i] |= src.words[i];
    }
}

/// Fast O(1) check whether `att` currently has any threat (`>= HFlex3`) on `board`.
#[inline]
pub fn has_any_vct_threat(board: &FastBoard, att: usize) -> bool {
    board.p4_count(att, Pattern4::AFive) > 0
        || board.p4_count(att, Pattern4::BFlex4) > 0
        || board.p4_count(att, Pattern4::CBlock4Flex3) > 0
        || board.p4_count(att, Pattern4::DBlock4Plus) > 0
        || board.p4_count(att, Pattern4::EBlock4) > 0
        || board.p4_count(att, Pattern4::FFlex3x2) > 0
        || board.p4_count(att, Pattern4::GFlex3Plus) > 0
        || board.p4_count(att, Pattern4::HFlex3) > 0
}

/// Helper to build a `FastBoard` from a list of `(x, y)` coordinates in Freestyle.
#[cfg(test)]
fn board_from_xy(moves: &[(usize, usize)]) -> FastBoard {
    use crate::constants::BOARD_SIZE;
    let mut fb = FastBoard::new(
        RuleSet::Freestyle,
        crate::fast_engine::board::CandRange::Square3Line4,
    );
    for &(x, y) in moves {
        fb.play(y * BOARD_SIZE + x);
    }
    fb
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::BOARD_SIZE;
    use crate::fast_engine::pattern::{FE_BLACK, FE_WHITE};

    #[test]
    fn vcf_finds_simple_four_three_win() {
        // Black: (5,7),(6,7) [horizontal open two] and (7,4),(7,5),(7,6) with White
        // blocking (7,3) -> (7,7) simultaneously makes vertical B4 + horizontal F3!
        let mut fb = board_from_xy(&[
            (5, 7),
            (7, 3),
            (6, 7),
            (0, 0),
            (7, 4),
            (0, 2),
            (7, 5),
            (0, 4),
            (7, 6),
            (0, 6),
        ]);
        assert_eq!(fb.side_to_move(), FE_BLACK);
        let mut solver = VctSolver::new(1 << 16);
        let res = solver.solve_vcf(&mut fb, 6, 10_000);
        assert_eq!(res.winning_move, Some(7 * BOARD_SIZE + 7));
    }

    #[test]
    fn vct_finds_double_open_three_win_in_freestyle() {
        // Black: (6,7),(8,7),(7,6),(7,8) -> (7,7) makes double open three (FFlex3x2),
        // which is legal and an instant win in Freestyle! (Keep White stones in corners.)
        let mut fb = board_from_xy(&[
            (6, 7),
            (0, 0),
            (8, 7),
            (0, 14),
            (7, 6),
            (14, 0),
            (7, 8),
            (14, 14),
        ]);
        let mut solver = VctSolver::new(1 << 16);
        // Pure VCF cannot win (no fours).
        assert_eq!(solver.solve_vcf(&mut fb, 6, 10_000).winning_move, None);
        // VCT with 1 threat finds (7,7) immediately!
        let res = solver.solve_vct(
            &mut fb,
            VctConfig {
                max_threats: 1,
                max_attack_moves: 6,
                node_limit: 10_000,
            },
            true,
        );
        assert_eq!(res.winning_move, Some(7 * BOARD_SIZE + 7));
        assert!(res.relevant_cells.test(7 * BOARD_SIZE + 7));
    }

    #[test]
    fn vct_respects_white_counter_four_refutation() {
        // Black has a double-three move at (7,7), BUT White already has an open-three
        // at (2,1),(2,2),(2,3) -> (2,4) is White's open-four! Black cannot play slow open-three.
        let mut fb = board_from_xy(&[
            (6, 7),
            (2, 1),
            (8, 7),
            (2, 2),
            (7, 6),
            (2, 3),
            (7, 8),
            (14, 14),
        ]);
        assert!(fb.p4_count(FE_WHITE, Pattern4::BFlex4) > 0);
        let mut solver = VctSolver::new(1 << 16);
        let res = solver.solve_vct(
            &mut fb,
            VctConfig {
                max_threats: 2,
                max_attack_moves: 8,
                node_limit: 10_000,
            },
            false,
        );
        assert_eq!(res.winning_move, None);
    }

    #[test]
    fn vct_solves_classic_huayue_move5_in_freestyle() {
        // Classic Huayue (花月) move 5 in Freestyle:
        // Black: H8(7,7), I9(8,8), I7(8,6); White: H9(7,8), A1(0,0), A3(0,2)
        // With 3 coordinated Black stones in the center, Black has an immediate Freestyle VCT win!
        let mut fb = board_from_xy(&[(7, 7), (7, 8), (8, 8), (0, 0), (8, 6), (0, 2)]);
        let mut solver = VctSolver::new(1 << 18);
        let res = solver.solve_vct(
            &mut fb,
            VctConfig {
                max_threats: 3,
                max_attack_moves: 12,
                node_limit: 20_000,
            },
            false,
        );
        assert!(
            res.winning_move.is_some(),
            "Huayue move 5 vs scattered White should have a quick Freestyle VCT win (nodes={})",
            res.nodes
        );
    }

    #[test]
    fn vct_cold_move_selection_is_invariant_under_all_d4_symmetries() {
        let base_moves = [(7, 7), (7, 8), (8, 8), (0, 0), (8, 6), (0, 2)];
        let cfg = VctConfig {
            max_threats: 3,
            max_attack_moves: 12,
            node_limit: 20_000,
        };

        let mut base_fb = board_from_xy(&base_moves);
        let mut base_solver = VctSolver::new(1 << 16);
        let base_mv = base_solver
            .solve_vct(&mut base_fb, cfg, false)
            .winning_move
            .expect("base VCT win");

        for sym in 0..8 {
            let mut rot_fb = FastBoard::new(
                RuleSet::Freestyle,
                crate::fast_engine::board::CandRange::Square3Line4,
            );
            for &(x, y) in &base_moves {
                rot_fb.play(transform_pos(y * BOARD_SIZE + x, sym));
            }
            let mut cold_solver = VctSolver::new(1 << 16);
            let rot_mv = cold_solver
                .solve_vct(&mut rot_fb, cfg, false)
                .winning_move
                .expect("rotated VCT win");
            assert_eq!(
                inverse_transform_pos(rot_mv, sym),
                base_mv,
                "cold VCT must select the symmetry-equivalent move for sym={sym}"
            );
        }
    }
}
