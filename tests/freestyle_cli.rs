use std::process::Command;

fn solve(args: &[&str], expected_code: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_freestyle_solve"))
        .args(args)
        .arg("--no-nnue")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(expected_code), "{text}");
    text
}

#[test]
fn reject_terminal_and_invalid_sequences() {
    for (mode, seq) in [
        ("--solve-seq", "H8 A1 I8 B1 J8 C1 K8 D1 A3 E1"),
        ("--top-black", "H8 A1 I8 B1 J8 C1 K8 D1 L8 E1"),
        ("--pass-split", "H8 A1 I8 B1 J8 C1 K8 D1 L8"),
    ] {
        assert!(solve(&[mode, seq], 2).contains("game over"));
    }
    assert!(solve(&["--solve-seq", "H8 H8"], 2).contains("H8"));
}

#[test]
fn forced_move_applies_to_proof_and_verification() {
    let seq = "H8 A1 I8 B1 J8 C1 K8 D1";
    let run = |mv, code| solve(&["--solve-seq", seq, "--force-move", mv], code);
    assert!(run("H8", 2).contains("occupied"));
    let loss = run("O15", 1);
    assert!(
        loss.contains("proven=false disproven=true") && !loss.contains("VERIFIED"),
        "{loss}"
    );
    let win = run("G8", 0);
    assert!(
        win.contains("best=G8") && win.contains("VERIFIED") && win.contains("book_hits=1"),
        "{win}"
    );
}

#[test]
fn horizon_is_unknown() {
    let res = solve(&["--solve-w2", "A1", "--max-ply", "1"], 1);
    assert!(
        res.contains("proven=false disproven=false") && res.contains("UNKNOWN"),
        "{res}"
    );
}
