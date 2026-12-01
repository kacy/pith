// ast_eval: rust counterpart of bench/ast_eval.pith.
//
// builds a deep recursive enum AST, runs a constant-folding and algebraic
// simplification rewrite pass, counts nodes, and evaluates across multiple
// variable environments. uses Box<Expr> for idiomatic recursive Rust enums.
//
// build: rustc -O -o bench/ast_eval_rust bench/ast_eval.rs
// run:   ./bench/ast_eval_rust <depth> <rounds>

use std::env;

const MOD: i64 = 1000000007;

enum Expr {
    Lit(i64),
    Var(i64),
    Neg(Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
}

fn arg_int(i: usize, fallback: i64) -> i64 {
    env::args()
        .nth(i)
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

fn build_expr(depth: i64, seed: i64) -> Expr {
    if depth <= 0 {
        if seed % 3 == 0 {
            return Expr::Var(seed % 4);
        }
        if seed % 5 == 0 {
            return Expr::Lit(0);
        }
        if seed % 7 == 0 {
            return Expr::Lit(1);
        }
        return Expr::Lit((seed % 23) - 11);
    }
    let s1 = (seed * 1103515245 + 12345) % 2147483647;
    let s2 = (s1 * 1103515245 + 12345) % 2147483647;
    let kind = seed % 10;
    if kind == 0 {
        return Expr::Neg(Box::new(build_expr(depth - 1, s1)));
    }
    if kind <= 3 {
        return Expr::Add(
            Box::new(build_expr(depth - 1, s1)),
            Box::new(build_expr(depth - 1, s2)),
        );
    }
    if kind <= 5 {
        return Expr::Sub(
            Box::new(build_expr(depth - 1, s1)),
            Box::new(build_expr(depth - 1, s2)),
        );
    }
    if kind <= 8 {
        return Expr::Mul(
            Box::new(build_expr(depth - 1, s1)),
            Box::new(build_expr(depth - 1, s2)),
        );
    }
    let s3 = (s2 * 1103515245 + 12345) % 2147483647;
    let cond_depth = if depth >= 2 { depth - 2 } else { 0 };
    Expr::Cond(
        Box::new(build_expr(cond_depth, s1)),
        Box::new(build_expr(depth - 1, s2)),
        Box::new(build_expr(depth - 1, s3)),
    )
}

fn simplify(e: Expr) -> Expr {
    match e {
        Expr::Lit(v) => Expr::Lit(v),
        Expr::Var(idx) => Expr::Var(idx),
        Expr::Neg(inner) => match simplify(*inner) {
            Expr::Lit(v) => Expr::Lit(-v),
            Expr::Neg(x) => *x,
            other => Expr::Neg(Box::new(other)),
        },
        Expr::Add(l, r) => match (simplify(*l), simplify(*r)) {
            (Expr::Lit(a), Expr::Lit(b)) => Expr::Lit((a + b) % MOD),
            (Expr::Lit(0), sr) => sr,
            (sl, Expr::Lit(0)) => sl,
            (sl, sr) => Expr::Add(Box::new(sl), Box::new(sr)),
        },
        Expr::Sub(l, r) => match (simplify(*l), simplify(*r)) {
            (Expr::Lit(a), Expr::Lit(b)) => Expr::Lit((a - b) % MOD),
            (sl, Expr::Lit(0)) => sl,
            (sl, sr) => Expr::Sub(Box::new(sl), Box::new(sr)),
        },
        Expr::Mul(l, r) => match (simplify(*l), simplify(*r)) {
            (Expr::Lit(a), Expr::Lit(b)) => Expr::Lit((a * b) % MOD),
            (Expr::Lit(0), _) | (_, Expr::Lit(0)) => Expr::Lit(0),
            (Expr::Lit(1), sr) => sr,
            (sl, Expr::Lit(1)) => sl,
            (sl, sr) => Expr::Mul(Box::new(sl), Box::new(sr)),
        },
        Expr::Cond(c, t, f) => {
            let sc = simplify(*c);
            let st = simplify(*t);
            let sf = simplify(*f);
            match sc {
                Expr::Lit(cv) => {
                    if cv > 0 {
                        st
                    } else {
                        sf
                    }
                }
                other => Expr::Cond(Box::new(other), Box::new(st), Box::new(sf)),
            }
        }
    }
}

fn count_nodes(e: &Expr) -> i64 {
    match e {
        Expr::Lit(_) | Expr::Var(_) => 1,
        Expr::Neg(inner) => 1 + count_nodes(inner),
        Expr::Add(l, r) | Expr::Sub(l, r) | Expr::Mul(l, r) => {
            1 + count_nodes(l) + count_nodes(r)
        }
        Expr::Cond(c, t, f) => 1 + count_nodes(c) + count_nodes(t) + count_nodes(f),
    }
}

fn eval(e: &Expr, v0: i64, v1: i64, v2: i64, v3: i64) -> i64 {
    match e {
        Expr::Lit(v) => *v,
        Expr::Var(idx) => match idx {
            0 => v0,
            1 => v1,
            2 => v2,
            _ => v3,
        },
        Expr::Neg(inner) => -eval(inner, v0, v1, v2, v3),
        Expr::Add(l, r) => (eval(l, v0, v1, v2, v3) + eval(r, v0, v1, v2, v3)) % MOD,
        Expr::Sub(l, r) => (eval(l, v0, v1, v2, v3) - eval(r, v0, v1, v2, v3)) % MOD,
        Expr::Mul(l, r) => (eval(l, v0, v1, v2, v3) * eval(r, v0, v1, v2, v3)) % MOD,
        Expr::Cond(c, t, f) => {
            if eval(c, v0, v1, v2, v3) > 0 {
                eval(t, v0, v1, v2, v3)
            } else {
                eval(f, v0, v1, v2, v3)
            }
        }
    }
}

fn main() {
    let depth = arg_int(1, 12);
    let rounds = arg_int(2, 200);
    let mut total_nodes: i64 = 0;
    let mut checksum: i64 = 0;
    for r in 0..rounds {
        let raw = build_expr(depth, r * 97 + 17);
        let opt = simplify(raw);
        total_nodes += count_nodes(&opt);
        for e in 0..8 {
            let v = eval(&opt, e - 3, e * 2 - 5, (e * 7) % 11 - 4, (r % 9) - 4);
            checksum = (checksum + v) % MOD;
        }
    }
    println!("ast_eval depth={depth} rounds={rounds} nodes={total_nodes}");
    println!("checksum={checksum}");
}
