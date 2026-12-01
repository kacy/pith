// ast_eval: go counterpart of bench/ast_eval.pith.
//
// builds a deep recursive expression AST, runs a constant-folding and
// algebraic-simplification rewrite pass that allocates new nodes and reuses
// surviving subtrees, counts nodes, and evaluates the simplified tree across
// multiple variable environments. exercises recursive heap trees, tagged
// dispatch (interface type switches, the idiomatic go AST shape) and GC
// turnover.
//
// build: go build -o bench/ast_eval_go bench/ast_eval.go
// run:   ./bench/ast_eval_go <depth> <rounds>
package main

import (
	"fmt"
	"os"
	"strconv"
)

const mod int64 = 1000000007

type Expr interface{ exprNode() }

type Lit struct{ v int64 }
type Var struct{ idx int }
type Neg struct{ inner Expr }
type Add struct{ l, r Expr }
type Sub struct{ l, r Expr }
type Mul struct{ l, r Expr }
type Cond struct{ c, t, f Expr }

func (*Lit) exprNode()  {}
func (*Var) exprNode()  {}
func (*Neg) exprNode()  {}
func (*Add) exprNode()  {}
func (*Sub) exprNode()  {}
func (*Mul) exprNode()  {}
func (*Cond) exprNode() {}

func argInt(i, fallback int) int {
	if len(os.Args) > i {
		if v, err := strconv.Atoi(os.Args[i]); err == nil && v > 0 {
			return v
		}
	}
	return fallback
}

func buildExpr(depth int, seed int64) Expr {
	if depth <= 0 {
		if seed%3 == 0 {
			return &Var{idx: int(seed % 4)}
		}
		if seed%5 == 0 {
			return &Lit{v: 0}
		}
		if seed%7 == 0 {
			return &Lit{v: 1}
		}
		return &Lit{v: (seed % 23) - 11}
	}
	s1 := (seed*1103515245 + 12345) % 2147483647
	s2 := (s1*1103515245 + 12345) % 2147483647
	kind := seed % 10
	if kind == 0 {
		return &Neg{inner: buildExpr(depth-1, s1)}
	}
	if kind <= 3 {
		return &Add{l: buildExpr(depth-1, s1), r: buildExpr(depth-1, s2)}
	}
	if kind <= 5 {
		return &Sub{l: buildExpr(depth-1, s1), r: buildExpr(depth-1, s2)}
	}
	if kind <= 8 {
		return &Mul{l: buildExpr(depth-1, s1), r: buildExpr(depth-1, s2)}
	}
	s3 := (s2*1103515245 + 12345) % 2147483647
	condDepth := depth - 2
	if condDepth < 0 {
		condDepth = 0
	}
	return &Cond{
		c: buildExpr(condDepth, s1),
		t: buildExpr(depth-1, s2),
		f: buildExpr(depth-1, s3),
	}
}

func simplify(e Expr) Expr {
	switch n := e.(type) {
	case *Lit:
		return n
	case *Var:
		return n
	case *Neg:
		s := simplify(n.inner)
		if lit, ok := s.(*Lit); ok {
			return &Lit{v: -lit.v}
		}
		if innerNeg, ok := s.(*Neg); ok {
			return innerNeg.inner
		}
		return &Neg{inner: s}
	case *Add:
		sl := simplify(n.l)
		sr := simplify(n.r)
		if ll, ok := sl.(*Lit); ok {
			if rl, ok := sr.(*Lit); ok {
				return &Lit{v: (ll.v + rl.v) % mod}
			}
			if ll.v == 0 {
				return sr
			}
		}
		if rl, ok := sr.(*Lit); ok && rl.v == 0 {
			return sl
		}
		return &Add{l: sl, r: sr}
	case *Sub:
		sl := simplify(n.l)
		sr := simplify(n.r)
		if ll, ok := sl.(*Lit); ok {
			if rl, ok := sr.(*Lit); ok {
				return &Lit{v: (ll.v - rl.v) % mod}
			}
		}
		if rl, ok := sr.(*Lit); ok && rl.v == 0 {
			return sl
		}
		return &Sub{l: sl, r: sr}
	case *Mul:
		sl := simplify(n.l)
		sr := simplify(n.r)
		if ll, ok := sl.(*Lit); ok {
			if rl, ok := sr.(*Lit); ok {
				return &Lit{v: (ll.v * rl.v) % mod}
			}
			if ll.v == 0 {
				return &Lit{v: 0}
			}
			if ll.v == 1 {
				return sr
			}
		}
		if rl, ok := sr.(*Lit); ok {
			if rl.v == 0 {
				return &Lit{v: 0}
			}
			if rl.v == 1 {
				return sl
			}
		}
		return &Mul{l: sl, r: sr}
	case *Cond:
		sc := simplify(n.c)
		st := simplify(n.t)
		sf := simplify(n.f)
		if cl, ok := sc.(*Lit); ok {
			if cl.v > 0 {
				return st
			}
			return sf
		}
		return &Cond{c: sc, t: st, f: sf}
	}
	return e
}

func countNodes(e Expr) int64 {
	switch n := e.(type) {
	case *Lit, *Var:
		return 1
	case *Neg:
		return 1 + countNodes(n.inner)
	case *Add:
		return 1 + countNodes(n.l) + countNodes(n.r)
	case *Sub:
		return 1 + countNodes(n.l) + countNodes(n.r)
	case *Mul:
		return 1 + countNodes(n.l) + countNodes(n.r)
	case *Cond:
		return 1 + countNodes(n.c) + countNodes(n.t) + countNodes(n.f)
	}
	return 0
}

func eval(e Expr, v0, v1, v2, v3 int64) int64 {
	switch n := e.(type) {
	case *Lit:
		return n.v
	case *Var:
		switch n.idx {
		case 0:
			return v0
		case 1:
			return v1
		case 2:
			return v2
		default:
			return v3
		}
	case *Neg:
		return -eval(n.inner, v0, v1, v2, v3)
	case *Add:
		return (eval(n.l, v0, v1, v2, v3) + eval(n.r, v0, v1, v2, v3)) % mod
	case *Sub:
		return (eval(n.l, v0, v1, v2, v3) - eval(n.r, v0, v1, v2, v3)) % mod
	case *Mul:
		return (eval(n.l, v0, v1, v2, v3) * eval(n.r, v0, v1, v2, v3)) % mod
	case *Cond:
		if eval(n.c, v0, v1, v2, v3) > 0 {
			return eval(n.t, v0, v1, v2, v3)
		}
		return eval(n.f, v0, v1, v2, v3)
	}
	return 0
}

func main() {
	depth := argInt(1, 12)
	rounds := argInt(2, 200)
	var totalNodes int64
	var checksum int64
	for r := 0; r < rounds; r++ {
		raw := buildExpr(depth, int64(r*97+17))
		opt := simplify(raw)
		totalNodes += countNodes(opt)
		for e := int64(0); e < 8; e++ {
			v := eval(opt, e-3, e*2-5, (e*7)%11-4, int64(r%9)-4)
			checksum = (checksum + v) % mod
		}
	}
	fmt.Printf("ast_eval depth=%d rounds=%d nodes=%d\n", depth, rounds, totalNodes)
	fmt.Printf("checksum=%d\n", checksum)
}
