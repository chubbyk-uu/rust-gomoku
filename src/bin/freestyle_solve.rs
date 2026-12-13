//! Offline CLI tool for solving and verifying 15x15 Freestyle Black-first-win
//! strategies using `Mix9svq` NNUE-guided DFPN + sound VCT + full-board Verifier.

use std::path::PathBuf;
use std::time::Duration;

use rust_gomoku::constants::BOARD_SIZE;
use rust_gomoku::fast_engine::board::{chebyshev_distance, CandRange, FastBoard};
use rust_gomoku::freestyle_solver::dfpn::{
    verify_and_seal_winning_book, verify_winning_book, DfpnConfig, FreestyleDfpnSolver,
};
use rust_gomoku::freestyle_solver::symmetry::{
    format_coord, parse_coord, unique_white_move2_orbits, CENTER_POS,
};
use rust_gomoku::freestyle_solver::vct::VctConfig;
use rust_gomoku::freestyle_solver::WinningBook;
use rust_gomoku::nnue::{
    load_mix9svq_evaluator_for_rule, resolve_default_nnue_dir, Mix9svqEvaluator,
};
use rust_gomoku::rules::RuleSet;

fn invalid(message: impl std::fmt::Display) -> ! {
    eprintln!("Invalid input: {message}");
    std::process::exit(2)
}

fn parse_position(seq: &str, black_to_move: bool) -> FastBoard {
    let mut board = rust_gomoku::Board::new();
    for token in seq.split_whitespace() {
        let pos =
            parse_coord(token).unwrap_or_else(|_| invalid(format!("invalid coordinate {token}")));
        board
            .play(pos as u16, None)
            .unwrap_or_else(|e| invalid(format!("{token}: {e:?}")));
        if board.is_terminal() {
            invalid(format!("game over at {token}"));
        }
    }
    if (board.move_count() % 2 == 0) != black_to_move {
        invalid(if black_to_move {
            "expected Black to move"
        } else {
            "expected White to move"
        });
    }
    FastBoard::from_legacy_board(&board, RuleSet::Freestyle, CandRange::Square3Line4)
}

fn parse_w2(token: &str) -> usize {
    let pos = parse_coord(token).unwrap_or_else(|_| invalid(format!("invalid White move {token}")));
    if pos == CENTER_POS {
        invalid("White move 2 cannot occupy H8");
    }
    pos
}

fn print_usage() {
    eprintln!(
        "Usage: freestyle_solve [OPTIONS]\n\
         \n\
         Modes:\n\
           --list-w2                 List all 35 unique White move-2 orbits after Black H8\n\
           --solve-w2 <COORD>        Prove Black forced win after H8 + <COORD> (e.g. I8, I9, H9, A1)\n\
           --solve-seq <MOVES>       Prove Black forced win after an even-length sequence (e.g. \"H8 H9 I9 G9\")\n\
           --pass-split <MOVES>      Prove White-Pass after odd-length sequence (e.g. \"H8 H9 I9\"), save far-move book to --out, print remaining White moves\n\
           --top-black <MOVES>       Print top-K NNUE+tactical Black moves after even-length sequence (K via --black-width)\n\
           --merge <DIR_OR_FILES>    Merge comma-separated .book files or a directory of .book files into --out\n\
           --verify <BOOK_PATH>      Verify an exported WinningBook on --w2 <COORD> (or full empty board if omitted)\n\
         \n\
         Options:\n\
           --w2 <COORD>              White move-2 coordinate for --verify\n\
           --add-move <SEQ:MV>       When merging, insert Black move <MV> after even sequence <SEQ> (repeatable)\n\
           --add-center              When merging, insert empty-board center H8\n\
           --out <BOOK_PATH>         Save extracted/merged WinningBook binary\n\
           --nnue-dir <DIR>          Explicit Mix9svq NNUE weight directory\n\
           --no-nnue                 Disable NNUE policy guidance (classical fallback)\n\
           --max-threats <N>         VCT max open-three threats (default: 4)\n\
           --max-attack <N>          VCT max total attacker moves (default: 16)\n\
           --vct-nodes <N>           VCT node limit per leaf query (default: 25000)\n\
           --seal-nodes <N>          VCT node limit during full-board seal/verify (default: 50000)\n\
           --black-width <N>         Top-K NNUE policy candidates per Black OR node (default: 6)\n\
           --force-move <COORD>      Restrict --solve-seq or --solve-w2 to this Black move\n\
           --max-ply <N>             Max DFPN ply depth from start (default: 24)\n\
           --max-nodes <N>           Max DFPN nodes (0 = unlimited, default: 500000)\n\
           --time-sec <N>            Wall-clock time limit in seconds (default: none)\n\
           --progress <N>            Progress log interval in DFPN nodes (default: 2000)\n"
    );
}

fn load_evaluator(nnue_dir: Option<&str>, no_nnue: bool) -> Option<Mix9svqEvaluator> {
    if no_nnue {
        return None;
    }
    let dir = resolve_default_nnue_dir(nnue_dir)?;
    match load_mix9svq_evaluator_for_rule(&dir, RuleSet::Freestyle) {
        Ok(ev) => {
            eprintln!("Loaded Mix9svq Freestyle NNUE from {}", dir.display());
            Some(ev)
        }
        Err(err) => {
            eprintln!(
                "Warning: failed to load Mix9svq from {}: {err} (falling back to classical ordering)",
                dir.display()
            );
            None
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        std::process::exit(1);
    }

    let mut list_w2 = false;
    let mut solve_w2: Option<String> = None;
    let mut solve_seq: Option<String> = None;
    let mut pass_split_seq: Option<String> = None;
    let mut top_black_seq: Option<String> = None;
    let mut merge_inputs: Vec<PathBuf> = Vec::new();
    let mut add_moves: Vec<(String, String)> = Vec::new();
    let mut add_center = false;
    let mut verify_path: Option<PathBuf> = None;
    let mut seal_book_path: Option<PathBuf> = None;
    let mut compress_path: Option<PathBuf> = None;
    let mut verify_w2: Option<String> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut nnue_dir: Option<String> = None;
    let mut no_nnue = false;

    let mut cfg = DfpnConfig::default();
    cfg.leaf_vct.node_limit = 800;
    cfg.seal_vct.node_limit = 50_000;

    let mut i = 0_usize;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print_usage();
                return;
            }
            "--list-w2" => {
                list_w2 = true;
            }
            "--no-nnue" => {
                no_nnue = true;
            }
            "--solve-w2" => {
                i += 1;
                solve_w2 = Some(
                    args.get(i)
                        .expect("--solve-w2 requires a coordinate")
                        .clone(),
                );
            }
            "--solve-seq" => {
                i += 1;
                solve_seq = Some(
                    args.get(i)
                        .expect("--solve-seq requires space-separated coordinates")
                        .clone(),
                );
            }
            "--pass-split" => {
                i += 1;
                pass_split_seq = Some(
                    args.get(i)
                        .expect("--pass-split requires odd-length space-separated coordinates")
                        .clone(),
                );
            }
            "--top-black" => {
                i += 1;
                top_black_seq = Some(
                    args.get(i)
                        .expect("--top-black requires even-length space-separated coordinates")
                        .clone(),
                );
            }
            "--merge" => {
                i += 1;
                let spec = args
                    .get(i)
                    .expect("--merge requires a path or comma-separated paths");
                for part in spec.split(',') {
                    if !part.trim().is_empty() {
                        merge_inputs.push(PathBuf::from(part.trim()));
                    }
                }
            }
            "--add-move" => {
                i += 1;
                let spec = args.get(i).expect("--add-move requires SEQ:MV");
                let (seq, mv) = spec
                    .split_once(':')
                    .expect("--add-move must be formatted as \"H8 H9:I9\"");
                add_moves.push((seq.to_string(), mv.to_string()));
            }
            "--add-center" => {
                add_center = true;
            }
            "--verify" => {
                i += 1;
                verify_path = Some(PathBuf::from(
                    args.get(i).expect("--verify requires a path"),
                ));
            }
            "--seal-book" => {
                i += 1;
                seal_book_path = Some(PathBuf::from(
                    args.get(i).expect("--seal-book requires a path"),
                ));
            }
            "--compress" => {
                i += 1;
                compress_path = Some(PathBuf::from(
                    args.get(i).expect("--compress requires a path"),
                ));
            }
            "--w2" => {
                i += 1;
                verify_w2 = Some(args.get(i).expect("--w2 requires a coordinate").clone());
            }
            "--out" => {
                i += 1;
                out_path = Some(PathBuf::from(args.get(i).expect("--out requires a path")));
            }
            "--nnue-dir" => {
                i += 1;
                nnue_dir = Some(args.get(i).expect("--nnue-dir requires a dir").clone());
            }
            "--max-threats" => {
                i += 1;
                let v: u8 = args[i].parse().expect("invalid --max-threats");
                cfg.leaf_vct.max_threats = v;
                cfg.seal_vct.max_threats = v;
            }
            "--max-attack" => {
                i += 1;
                let v: u8 = args[i].parse().expect("invalid --max-attack");
                cfg.leaf_vct.max_attack_moves = v;
                cfg.seal_vct.max_attack_moves = v;
            }
            "--vct-nodes" => {
                i += 1;
                cfg.leaf_vct.node_limit = args[i].parse().expect("invalid --vct-nodes");
            }
            "--seal-nodes" => {
                i += 1;
                cfg.seal_vct.node_limit = args[i].parse().expect("invalid --seal-nodes");
            }
            "--black-width" => {
                i += 1;
                cfg.black_width = args[i].parse().expect("invalid --black-width");
            }
            "--force-move" => {
                i += 1;
                let mv = args
                    .get(i)
                    .and_then(|s| parse_coord(s).ok())
                    .unwrap_or_else(|| invalid("invalid --force-move coordinate"));
                cfg.force_root_move = Some(mv);
            }
            "--max-ply" => {
                i += 1;
                cfg.max_ply = args[i].parse().expect("invalid --max-ply");
            }
            "--max-nodes" => {
                i += 1;
                cfg.max_nodes = args[i].parse().expect("invalid --max-nodes");
            }
            "--time-sec" => {
                i += 1;
                let s: u64 = args[i].parse().expect("invalid --time-sec");
                cfg.time_limit = Some(Duration::from_secs(s));
            }
            "--progress" => {
                i += 1;
                cfg.progress_interval_nodes = args[i].parse().expect("invalid --progress");
            }
            other => {
                eprintln!("Unknown argument: {other}");
                print_usage();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if cfg.force_root_move.is_some()
        && (solve_seq.is_some() == solve_w2.is_some()
            || list_w2
            || pass_split_seq.is_some()
            || top_black_seq.is_some()
            || !merge_inputs.is_empty()
            || !add_moves.is_empty()
            || verify_path.is_some()
            || seal_book_path.is_some()
            || compress_path.is_some())
    {
        invalid("--force-move requires --solve-seq or --solve-w2");
    }

    if list_w2 {
        let orbits = unique_white_move2_orbits();
        println!("35 unique White move-2 orbits after Black H8 (7,7):");
        for (idx, &pos) in orbits.iter().enumerate() {
            let x = pos % BOARD_SIZE;
            let y = pos / BOARD_SIZE;
            let dist = chebyshev_distance(CENTER_POS as u16, pos as u16);
            println!(
                "  {:2}. {:>3}  ({:2},{:2})  chebyshev_dist={}",
                idx + 1,
                format_coord(pos),
                x,
                y,
                dist
            );
        }
        return;
    }

    if let Some(in_path) = compress_path {
        let out = out_path.expect("--compress requires --out <BOOK_PATH>");
        let t0 = std::time::Instant::now();
        let book = WinningBook::load_from_file(&in_path).expect("failed to load input WinningBook");
        book.save_compact_v2(&out)
            .expect("failed to save compact v2 WinningBook");
        let in_bytes = std::fs::metadata(&in_path).map(|m| m.len()).unwrap_or(0);
        let out_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        let t1 = std::time::Instant::now();
        let reloaded = WinningBook::load_from_file(&out).expect("failed to reload v2 WinningBook");
        let load_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(reloaded.len(), book.len(), "v2 entry count mismatch");
        println!(
            "Compressed {} ({} entries): {:.2} MB -> {:.2} MB ({:.1}% smaller, 0 collisions, v2 load={:.1}ms, total={:.2}s)",
            out.display(),
            reloaded.len(),
            in_bytes as f64 / (1024.0 * 1024.0),
            out_bytes as f64 / (1024.0 * 1024.0),
            (1.0 - out_bytes as f64 / in_bytes.max(1) as f64) * 100.0,
            load_ms,
            t0.elapsed().as_secs_f64()
        );
        return;
    }

    if let Some(book_path) = seal_book_path {
        let mut book = WinningBook::load_from_file(&book_path).expect("failed to load WinningBook");
        let fb = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        let verify_vct = VctConfig {
            max_threats: book.vct_max_depth as u8,
            max_attack_moves: cfg.seal_vct.max_attack_moves,
            node_limit: cfg.seal_vct.node_limit,
        };
        println!(
            "Sealing & verifying WinningBook ({} entries, vct_max_depth={}) from EMPTY 15x15 board...",
            book.len(),
            book.vct_max_depth
        );
        match verify_and_seal_winning_book(&fb, &mut book, verify_vct) {
            Ok((rep, added)) => {
                println!(
                    "SEALED & VERIFIED 100% SOUND in {:.2}s (added {} cold-VCT leaf entries): unique_black={} book_hits={} vct_leaves={} immediate={} white_branches={} max_ply={}",
                    rep.elapsed.as_secs_f64(),
                    added,
                    rep.unique_black_nodes,
                    rep.book_hits,
                    rep.vct_leaf_wins,
                    rep.immediate_wins,
                    rep.white_branches_checked,
                    rep.max_ply
                );
                let save_to = out_path.unwrap_or(book_path);
                book.save_to_file(&save_to)
                    .expect("failed to save sealed WinningBook");
                println!(
                    "Saved sealed WinningBook ({} entries) to {}",
                    book.len(),
                    save_to.display()
                );
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(book_path) = verify_path {
        let book = WinningBook::load_from_file(&book_path).expect("failed to load WinningBook");
        let mut fb = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        if let Some(w2_str) = verify_w2 {
            let w2 = parse_w2(&w2_str);
            fb.play(CENTER_POS);
            fb.play(w2);
            println!(
                "Verifying WinningBook ({} entries, vct_max_depth={}) on H8 + {}...",
                book.len(),
                book.vct_max_depth,
                format_coord(w2)
            );
        } else {
            println!(
                "Verifying WinningBook ({} entries, vct_max_depth={}) from EMPTY 15x15 board...",
                book.len(),
                book.vct_max_depth
            );
        }

        let verify_vct = VctConfig {
            max_threats: book.vct_max_depth as u8,
            max_attack_moves: cfg.seal_vct.max_attack_moves,
            node_limit: cfg.seal_vct.node_limit,
        };
        match verify_winning_book(&fb, &book, verify_vct) {
            Ok(rep) => {
                println!(
                    "VERIFIED 100% SOUND in {:.2}s: unique_black={} book_hits={} vct_leaves={} immediate={} white_branches={} max_ply={}",
                    rep.elapsed.as_secs_f64(),
                    rep.unique_black_nodes,
                    rep.book_hits,
                    rep.vct_leaf_wins,
                    rep.immediate_wins,
                    rep.white_branches_checked,
                    rep.max_ply
                );
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if !merge_inputs.is_empty() {
        let out = out_path.expect("--merge requires --out <BOOK_PATH>");
        let mut files = Vec::new();
        for inp in merge_inputs {
            if inp.is_dir() {
                let mut dir_files: Vec<PathBuf> = std::fs::read_dir(&inp)
                    .expect("failed to read merge dir")
                    .filter_map(|e| e.ok().map(|x| x.path()))
                    .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("book"))
                    .collect();
                dir_files.sort();
                files.extend(dir_files);
            } else {
                files.push(inp);
            }
        }
        let mut loaded_books = Vec::with_capacity(files.len());
        for f in &files {
            let b = WinningBook::load_from_file(f)
                .unwrap_or_else(|e| panic!("failed to load {}: {e}", f.display()));
            loaded_books.push(b);
        }
        let book_refs: Vec<&WinningBook> = loaded_books.iter().collect();
        let mut merged =
            match WinningBook::merge_books_in_order(cfg.seal_vct.max_threats as u16, &book_refs) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("merge failed: {err}");
                    std::process::exit(1);
                }
            };
        if add_center {
            merged.insert_empty_board_center();
        }
        for (seq_str, mv_str) in add_moves {
            let fb = parse_position(&seq_str, true);
            let mv = parse_coord(&mv_str).unwrap_or_else(|_| invalid("invalid move in --add-move"));
            if !fb.is_empty(mv) {
                invalid(format!("occupied move {mv_str}"));
            }
            let (ckey, csym) =
                rust_gomoku::freestyle_solver::symmetry::canonical_key_from_board(&fb);
            merged.insert_oriented(ckey, csym, mv);
        }
        merged
            .save_to_file(&out)
            .expect("failed to save merged book");
        let out_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        let fmt_label = if merged.is_compact_v2() {
            "v2 compact"
        } else {
            "v1"
        };
        println!(
            "Merged {} book file(s) -> {} ({} entries, {} bytes, {})",
            files.len(),
            out.display(),
            merged.len(),
            out_bytes,
            fmt_label
        );
        return;
    }

    if let Some(seq_str) = top_black_seq {
        let mut fb = parse_position(&seq_str, true);
        let mut eval_opt = load_evaluator(nnue_dir.as_deref(), no_nnue);
        let moves = rust_gomoku::freestyle_solver::dfpn::ranked_black_candidates(
            &mut fb,
            eval_opt.as_mut(),
            cfg.black_width,
        );
        let s: Vec<String> = moves.into_iter().map(format_coord).collect();
        println!("{}", s.join(" "));
        return;
    }

    if let Some(seq_str) = pass_split_seq {
        let mut fb = parse_position(&seq_str, false);
        let mut eval_opt = load_evaluator(nnue_dir.as_deref(), no_nnue);
        let mut solver = FreestyleDfpnSolver::new(cfg, eval_opt.as_mut());
        let (book, remaining) = solver
            .prove_pass_split(&mut fb, cfg.seal_vct)
            .expect("pass-split failed");
        if let Some(out) = out_path {
            book.save_to_file(&out)
                .expect("failed to save pass-split book");
            eprintln!(
                "Saved pass-split base book ({} entries) to {}",
                book.len(),
                out.display()
            );
        }
        let rem_str: Vec<String> = remaining.iter().map(|&p| format_coord(p)).collect();
        eprintln!(
            "Pass-split for [{}]: {} entries cover far moves; {} remaining White moves to solve in parallel:",
            seq_str,
            book.len(),
            rem_str.len()
        );
        println!("{}", rem_str.join(" "));
        return;
    }

    if let Some(seq_str) = solve_seq {
        let mut fb = parse_position(&seq_str, true);
        run_solve_and_verify(
            &mut fb,
            &seq_str,
            cfg,
            nnue_dir.as_deref(),
            no_nnue,
            out_path,
        );
        return;
    }

    if let Some(w2_str) = solve_w2 {
        let w2 = parse_w2(&w2_str);

        let mut fb = FastBoard::new(RuleSet::Freestyle, CandRange::Square3Line4);
        fb.play(CENTER_POS);
        fb.play(w2);
        let label = format!(
            "H8 {} (dist={})",
            format_coord(w2),
            chebyshev_distance(CENTER_POS as u16, w2 as u16)
        );
        run_solve_and_verify(&mut fb, &label, cfg, nnue_dir.as_deref(), no_nnue, out_path);
        return;
    }

    print_usage();
}

fn run_solve_and_verify(
    fb: &mut FastBoard,
    label: &str,
    cfg: DfpnConfig,
    nnue_dir: Option<&str>,
    no_nnue: bool,
    out_path: Option<PathBuf>,
) {
    if let Some(mv) = cfg.force_root_move {
        if !fb.is_empty(mv) {
            invalid(format!("occupied --force-move {}", format_coord(mv)));
        }
        println!("Proof restricted to Black first move {}", format_coord(mv));
    }
    println!("Solving 15x15 Freestyle Black-win after {label}...");
    println!(
        "Config: leaf_vct=({}/{}, {}n), seal_vct=({}/{}, {}n), black_width={}, max_ply={}, max_nodes={}",
        cfg.leaf_vct.max_threats,
        cfg.leaf_vct.max_attack_moves,
        cfg.leaf_vct.node_limit,
        cfg.seal_vct.max_threats,
        cfg.seal_vct.max_attack_moves,
        cfg.seal_vct.node_limit,
        cfg.black_width,
        cfg.max_ply,
        cfg.max_nodes
    );

    let mut eval_opt = load_evaluator(nnue_dir, no_nnue);
    let mut solver = FreestyleDfpnSolver::new(cfg, eval_opt.as_mut());
    let res = solver.prove(fb);

    println!(
        "Result: proven={} disproven={} aborted={} best={} dfpn_nodes={} vct_calls={} vct_wins={} seals={}/{} tt={} elapsed={:.2}s",
        res.proven,
        res.disproven,
        res.aborted,
        res.best_move
            .map(format_coord)
            .unwrap_or_else(|| "NONE".to_string()),
        res.dfpn_nodes,
        res.vct_calls,
        res.vct_wins,
        res.seal_rescues,
        res.seal_checks,
        res.tt_entries,
        res.elapsed.as_secs_f64()
    );

    if !res.proven && !res.disproven {
        println!("UNKNOWN: no proof or exhaustive disproof within search limits");
    }

    if res.proven {
        let book = solver
            .extract_winning_book(fb, cfg.seal_vct)
            .expect("book extraction failed");
        println!(
            "Extracted compact WinningBook: {} Black entries ({} bytes raw)",
            book.len(),
            24 + book.len() * 17
        );
        let rep = verify_winning_book(fb, &book, cfg.seal_vct)
            .expect("INDEPENDENT FULL-BOARD VERIFIER FAILED");
        println!(
            "VERIFIED 100% SOUND in {:.2}s: unique_black={} book_hits={} vct_leaves={} immediate={} white_branches={} max_ply={}",
            rep.elapsed.as_secs_f64(),
            rep.unique_black_nodes,
            rep.book_hits,
            rep.vct_leaf_wins,
            rep.immediate_wins,
            rep.white_branches_checked,
            rep.max_ply
        );
        if let Some(path) = out_path {
            book.save_to_file(&path)
                .expect("failed to save WinningBook");
            println!("Saved WinningBook to {}", path.display());
        }
    } else {
        std::process::exit(1);
    }
}
