; inline fast paths, the llvm twins of ir_consumer/fast_paths. every one is
; alwaysinline and falls back to the runtime function it stands in for.

@PITH_PREEMPT_REQUESTED = external hidden global i32, align 4
@PITH_RUNTIME_SWITCHES = external hidden global i8, align 1
@PITH_ALONE = external hidden global i8, align 1
@PITH_UNIT_VARIANTS = external hidden constant [{UNIT_VARIANTS} x [{UNIT_VARIANT_SIZE} x i8]], align 8

declare i64 @llvm.ctlz.i64(i64, i1 immarg)
declare i64 @llvm.cttz.i64(i64, i1 immarg)
declare i64 @llvm.smin.i64(i64, i64)
declare i1 @llvm.is.constant.i64(i64)
declare i64 @llvm.smax.i64(i64, i64)
declare i64 @llvm.umax.i64(i64, i64)
declare i64 @llvm.uadd.sat.i64(i64, i64)
declare i64 @llvm.abs.i64(i64, i1 immarg)
declare i64 @llvm.sadd.sat.i64(i64, i64)
declare double @llvm.sqrt.f64(double)
declare i64 @llvm.fshl.i64(i64, i64, i64)
declare i64 @llvm.fshr.i64(i64, i64, i64)
declare i32 @llvm.fshl.i32(i32, i32, i32)
declare i32 @llvm.fshr.i32(i32, i32, i32)
declare {i64, i1} @llvm.sadd.with.overflow.i64(i64, i64)
declare {i64, i1} @llvm.ssub.with.overflow.i64(i64, i64)
declare {i64, i1} @llvm.smul.with.overflow.i64(i64, i64)
declare {i64, i1} @llvm.uadd.with.overflow.i64(i64, i64)
declare {i64, i1} @llvm.usub.with.overflow.i64(i64, i64)
declare {i64, i1} @llvm.umul.with.overflow.i64(i64, i64)

; hands out memory that nothing else can reach, as malloc does. the fields are
; not set, so only code that stores all of them next may call it.
declare nonnull align 8 noalias ptr @pith_struct_alloc_unset(i64) nounwind memory(inaccessiblemem: readwrite)
declare void @pith_cstring_release_last(i64) nounwind
declare void @llvm.prefetch.p0(ptr, i32 immarg, i32 immarg, i32 immarg)

; the same, taking a recycled block in place when this thread has one. `fields`
; is a constant that the pool has a freelist for. a task can wake up on another
; thread, so the pool is read with one instruction that names the thread register
; itself: there is no address to keep across a call, and `sideeffect` keeps the
; read next to its use.
define internal ptr @pith.struct_new(i64 %fields) alwaysinline nounwind {
  %pool = call ptr asm sideeffect "movq %fs:PITH_STRUCT_POOL@tpoff, $0", "=r"() nounwind memory(inaccessiblemem: readwrite)
  %none = icmp eq ptr %pool, null
  br i1 %none, label %s, label %l, !prof !0
l:
  %words = shl nuw nsw i64 %fields, 3
  %total = add nuw nsw i64 %words, {STRUCT_HEADER}
  %heads = getelementptr inbounds i8, ptr %pool, i64 {STRUCT_POOL_HEADS}
  %hp = getelementptr inbounds i8, ptr %heads, i64 %total
  %b = load ptr, ptr %hp, align 8, !tbaa !31
  %some = icmp ne ptr %b, null
  br i1 %some, label %t, label %s, !prof !24
t:
  ; no tag: the link lies where the header's counts go
  %np = getelementptr inbounds i8, ptr %b, i64 {STRUCT_POOL_NEXT}
  %n = load ptr, ptr %np, align 8
  call void @llvm.prefetch.p0(ptr %n, i32 0, i32 3, i32 1)
  store ptr %n, ptr %hp, align 8, !tbaa !31
  %kp = getelementptr inbounds i8, ptr %pool, i64 {STRUCT_POOL_BYTES}
  %k = load i64, ptr %kp, align 8, !tbaa !31
  %k1 = sub i64 %k, %total
  store i64 %k1, ptr %kp, align 8, !tbaa !31
  store i32 {STRUCT_MAGIC}, ptr %b, align 8, !tbaa !4
  %cp = getelementptr inbounds i8, ptr %b, i64 {STRUCT_STRONG_OFFSET}
  store i32 1, ptr %cp, align 4, !tbaa !5
  %wp = getelementptr inbounds i8, ptr %b, i64 {STRUCT_WEAK_OFFSET}
  store i32 1, ptr %wp, align 8, !tbaa !4
  %fp = getelementptr inbounds i8, ptr %b, i64 {STRUCT_DEAD_OFFSET}
  store i32 0, ptr %fp, align 4, !tbaa !4
  %sp = getelementptr inbounds i8, ptr %b, i64 {STRUCT_SIZE_OFFSET}
  store i64 %words, ptr %sp, align 8, !tbaa !4
  %dp = getelementptr inbounds i8, ptr %b, i64 {STRUCT_DTOR_OFFSET}
  store i64 0, ptr %dp, align 8, !tbaa !4
  %v = getelementptr inbounds i8, ptr %b, i64 {STRUCT_HEADER}
  ret ptr %v
s:
  %r = call ptr @pith_struct_alloc_unset(i64 %fields)
  ret ptr %r
}

; the call sits behind a convention that saves every register, so a loop keeps
; its values in registers across a safepoint it almost never takes.
define internal preserve_allcc void @pith.yield_stub() noinline cold nounwind "frame-pointer"="all" {
  call void @pith_green_maybe_yield()
  ret void
}

define internal void @pith.safepoint() alwaysinline nounwind {
  %f = load atomic i32, ptr @PITH_PREEMPT_REQUESTED monotonic, align 4, !tbaa !7
  %c = icmp ne i32 %f, 0
  br i1 %c, label %y, label %d, !prof !0
y:
  call preserve_allcc void @pith.yield_stub() cold nounwind, !tbaa !21
  br label %d
d:
  ret void
}

define internal void @pith.safepoint_if(i1 %c) alwaysinline nounwind {
  br i1 %c, label %y, label %d
y:
  call void @pith.safepoint()
  br label %d
d:
  ret void
}

; the atomic operations of runtime/src/atomics.rs. inlining one keeps its order: llvm
; moves no other access past it that the order forbids.
define internal i64 @pith.atomic_load(i64 %word) alwaysinline nounwind {
  %p = inttoptr i64 %word to ptr
  %v = load atomic i64, ptr %p acquire, align 8
  ret i64 %v
}

define internal i64 @pith.atomic_load_relaxed(i64 %word) alwaysinline nounwind {
  %p = inttoptr i64 %word to ptr
  %v = load atomic i64, ptr %p monotonic, align 8
  ret i64 %v
}

define internal void @pith.atomic_store(i64 %word, i64 %v) alwaysinline nounwind {
  %p = inttoptr i64 %word to ptr
  store atomic i64 %v, ptr %p release, align 8
  ret void
}

define internal void @pith.atomic_store_relaxed(i64 %word, i64 %v) alwaysinline nounwind {
  %p = inttoptr i64 %word to ptr
  store atomic i64 %v, ptr %p monotonic, align 8
  ret void
}

define internal i64 @pith.atomic_compare_set(i64 %word, i64 %old, i64 %new) alwaysinline nounwind {
  %p = inttoptr i64 %word to ptr
  %r = cmpxchg ptr %p, i64 %old, i64 %new acq_rel acquire, align 8
  %v = extractvalue {i64, i1} %r, 0
  ret i64 %v
}

define internal i64 @pith.atomic_add(i64 %word, i64 %delta) alwaysinline nounwind {
  %p = inttoptr i64 %word to ptr
  %v = atomicrmw add ptr %p, i64 %delta acq_rel, align 8
  ret i64 %v
}

define internal void @pith.atomic_fence() alwaysinline nounwind {
  fence seq_cst
  ret void
}

define internal i64 @pith.fit(i64 %x, i64 %lo, i64 %span) alwaysinline nounwind {
  %s = sub i64 %x, %lo
  %bad = icmp ugt i64 %s, %span
  br i1 %bad, label %t, label %ok, !prof !0
t:
  call void {TRAP}
  unreachable
ok:
  ret i64 %x
}

define internal i64 @pith.div(i64 %a, i64 %b) alwaysinline nounwind {
  %z = icmp eq i64 %b, 0
  br i1 %z, label %e0, label %n0, !prof !0
e0:
  %r0 = call preserve_allcc i64 @cold.pith_runtime_error(i64 {ERR_DIV_ZERO}) cold
  ret i64 %r0
n0:
  %m = icmp eq i64 %a, -9223372036854775808
  %o = icmp eq i64 %b, -1
  %mo = and i1 %m, %o
  br i1 %mo, label %e1, label %n1, !prof !0
e1:
  %r1 = call preserve_allcc i64 @cold.pith_runtime_error(i64 {ERR_DIV_OVERFLOW}) cold
  ret i64 %r1
n1:
  %r = sdiv i64 %a, %b
  ret i64 %r
}

define internal i64 @pith.mod(i64 %a, i64 %b) alwaysinline nounwind {
  %z = icmp eq i64 %b, 0
  br i1 %z, label %e0, label %n0, !prof !0
e0:
  %r0 = call preserve_allcc i64 @cold.pith_runtime_error(i64 {ERR_DIV_ZERO}) cold
  ret i64 %r0
n0:
  %m = icmp eq i64 %a, -9223372036854775808
  %o = icmp eq i64 %b, -1
  %mo = and i1 %m, %o
  br i1 %mo, label %e1, label %n1, !prof !0
e1:
  %r1 = call preserve_allcc i64 @cold.pith_runtime_error(i64 {ERR_DIV_OVERFLOW}) cold
  ret i64 %r1
n1:
  %r = srem i64 %a, %b
  ret i64 %r
}

define internal i64 @pith.udiv(i64 %a, i64 %b) alwaysinline nounwind {
  %z = icmp eq i64 %b, 0
  br i1 %z, label %e0, label %n0, !prof !0
e0:
  %r0 = call preserve_allcc i64 @cold.pith_runtime_error(i64 {ERR_DIV_ZERO}) cold
  ret i64 %r0
n0:
  %r = udiv i64 %a, %b
  ret i64 %r
}

define internal i64 @pith.urem(i64 %a, i64 %b) alwaysinline nounwind {
  %z = icmp eq i64 %b, 0
  br i1 %z, label %e0, label %n0, !prof !0
e0:
  %r0 = call preserve_allcc i64 @cold.pith_runtime_error(i64 {ERR_DIV_ZERO}) cold
  ret i64 %r0
n0:
  %r = urem i64 %a, %b
  ret i64 %r
}

define internal i64 @pith.optval(i64 %o) alwaysinline nounwind {
  %z = icmp eq i64 %o, 0
  br i1 %z, label %n, label %s
s:
  %p = inttoptr i64 %o to ptr
  %q = getelementptr inbounds i8, ptr %p, i64 8
  %v = load i64, ptr %q, align 8, !tbaa !3
  ret i64 %v
n:
  ret i64 0
}
define internal i64 @pith.optval_checked(i64 %o) alwaysinline nounwind {
  %z = icmp eq i64 %o, 0
  br i1 %z, label %n, label %s
s:
  call void @pith.quarantine(i64 %o)
  %p = inttoptr i64 %o to ptr
  %q = getelementptr inbounds i8, ptr %p, i64 8
  %v = load i64, ptr %q, align 8, !tbaa !3
  ret i64 %v
n:
  ret i64 0
}

; a handle the runtime could dereference: past the first page and aligned.
define internal i1 @pith.addressable(i64 %h, i64 %align) alwaysinline nounwind {
  %big = icmp uge i64 %h, 4096
  %m = sub i64 %align, 1
  %low = and i64 %h, %m
  %al = icmp eq i64 %low, 0
  %ok = and i1 %big, %al
  ret i1 %ok
}

; the base to read a header through: the handle when it holds the magic word,
; and a zeroed stand-in otherwise.
define internal ptr @pith.header(i64 %h, i64 %align, i64 %off, i32 %magic) alwaysinline nounwind {
  %ok = call i1 @pith.addressable(i64 %h, i64 %align)
  %hp = inttoptr i64 %h to ptr
  %b = select i1 %ok, ptr %hp, ptr getelementptr inbounds (i8, ptr @PITH_INVALID_HANDLE_SENTINEL, i64 32), !prof !9
  %mp = getelementptr i8, ptr %b, i64 %off
  %m = load i32, ptr %mp, align 4, !tbaa !1
  %mok = icmp eq i32 %m, %magic
  %safe = select i1 %mok, ptr %b, ptr getelementptr inbounds (i8, ptr @PITH_INVALID_HANDLE_SENTINEL, i64 32), !prof !9
  ret ptr %safe
}
@PITH_INVALID_HANDLE_SENTINEL = external hidden constant [192 x i8], align 64

define internal ptr @pith.list_base(i64 %l) alwaysinline nounwind {
  %b = call ptr @pith.header(i64 %l, i64 {LIST_HANDLE_ALIGN}, i64 0, i32 {LIST_MAGIC})
  ret ptr %b
}
define internal i64 @pith.list_len8(ptr %b) alwaysinline nounwind {
  %lp = getelementptr i8, ptr %b, i64 {LIST_LEN}
  %n = load i64, ptr %lp, align 8, !tbaa !1, !range !8
  ret i64 %n
}
; loaded next to the length and ahead of the bounds check: the base is always
; readable, and only an unconditional load can leave a loop.
define internal ptr @pith.list_data(ptr %b) alwaysinline nounwind {
  %dp = getelementptr i8, ptr %b, i64 {LIST_PTR}
  %d = load ptr, ptr %dp, align 8, !tbaa !1
  ret ptr %d
}

define internal i64 @pith.list_get_strict(i64 %l, i64 %i) alwaysinline nounwind {
  %b = call ptr @pith.list_base(i64 %l)
  %n = call i64 @pith.list_len8(ptr %b)
  %d = call ptr @pith.list_data(ptr %b)
  %in = icmp ult i64 %i, %n
  br i1 %in, label %f, label %s, !prof !9
f:
  %e = getelementptr inbounds i64, ptr %d, i64 %i
  %v = load i64, ptr %e, align 8, !tbaa !2
  ret i64 %v
s:
  %r = call preserve_allcc i64 @cold.pith_list_get_value_strict(i64 %l, i64 %i) cold memory(read, inaccessiblemem: readwrite), !tbaa !21
  ret i64 %r
}

; the same for a list of floats, whose elements stay out of the integer registers
define internal double @pith.list_get_strict_float(i64 %l, i64 %i) alwaysinline nounwind {
  %b = call ptr @pith.list_base(i64 %l)
  %n = call i64 @pith.list_len8(ptr %b)
  %d = call ptr @pith.list_data(ptr %b)
  %in = icmp ult i64 %i, %n
  br i1 %in, label %f, label %s, !prof !9
f:
  %e = getelementptr inbounds i64, ptr %d, i64 %i
  %v = load double, ptr %e, align 8, !tbaa !2
  ret double %v
s:
  %r = call preserve_allcc i64 @cold.pith_list_get_value_strict(i64 %l, i64 %i) cold memory(read, inaccessiblemem: readwrite), !tbaa !21
  %x = bitcast i64 %r to double
  ret double %x
}

define internal i64 @pith.list_get(i64 %l, i64 %i) alwaysinline nounwind {
  %b = call ptr @pith.list_base(i64 %l)
  %n = call i64 @pith.list_len8(ptr %b)
  %d = call ptr @pith.list_data(ptr %b)
  %in = icmp ult i64 %i, %n
  br i1 %in, label %f, label %s
f:
  %e = getelementptr inbounds i64, ptr %d, i64 %i
  %v = load i64, ptr %e, align 8, !tbaa !2
  ret i64 %v
s:
  ret i64 0
}

define internal {i64, i64} @pith.list_get_opt(i64 %l, i64 %i) alwaysinline nounwind {
  %b = call ptr @pith.list_base(i64 %l)
  %n = call i64 @pith.list_len8(ptr %b)
  %d = call ptr @pith.list_data(ptr %b)
  %in = icmp ult i64 %i, %n
  br i1 %in, label %f, label %s, !prof !9
f:
  %e = getelementptr inbounds i64, ptr %d, i64 %i
  %v = load i64, ptr %e, align 8, !tbaa !2
  %r1 = insertvalue {i64, i64} {i64 1, i64 undef}, i64 %v, 1
  ret {i64, i64} %r1
s:
  ret {i64, i64} zeroinitializer
}

define internal i64 @pith.list_len(i64 %l) alwaysinline nounwind {
  %b = call ptr @pith.list_base(i64 %l)
  %ep = getelementptr i8, ptr %b, i64 {LIST_ELEM_SIZE}
  %es = load i64, ptr %ep, align 8, !tbaa !1
  %is8 = icmp eq i64 %es, 8
  %n = call i64 @pith.list_len8(ptr %b)
  br i1 %is8, label %f, label %s, !prof !9
f:
  ret i64 %n
s:
  %r = call preserve_allcc i64 @cold.pith_list_len(i64 %l) cold willreturn memory(read), !tbaa !21
  ret i64 %r
}

; a list whose elements are plain words, so a store has nothing to release.
define internal i1 @pith.list_plain(ptr %b) alwaysinline nounwind {
  %tp = getelementptr i8, ptr %b, i64 {LIST_TAG}
  %t = load i32, ptr %tp, align 4, !tbaa !1
  %prim = icmp eq i32 %t, {LIST_TAG_PRIMITIVE}
  ret i1 %prim
}

; a power of two no smaller than any |d[i]| for i in from..to, which must not be
; empty. `x ^ (x + x)` has a bit set at the highest place where x's bits stop
; repeating the sign, and it needs only instructions every x86-64 cpu has.
define internal i64 @pith.largest(ptr %d, i64 %from, i64 %to) nounwind memory(argmem: read) {
entry:
  br label %loop
loop:
  %i = phi i64 [ %from, %entry ], [ %i1, %loop ]
  %m = phi i64 [ 1, %entry ], [ %m1, %loop ]
  %e = getelementptr i64, ptr %d, i64 %i
  %x = load i64, ptr %e, align 8, !tbaa !2
  %x2 = add i64 %x, %x
  %y = xor i64 %x, %x2
  %m1 = or i64 %m, %y
  %i1 = add nsw i64 %i, 1
  %more = icmp slt i64 %i1, %to
  br i1 %more, label %loop, label %done
done:
  %z = call i64 @llvm.ctlz.i64(i64 %m1, i1 true)
  %r = lshr i64 -9223372036854775808, %z
  ret i64 %r
}

; whether `xs[i] = v` can store in place: plain words, in bounds.
define internal i1 @pith.list_settable(ptr %b, i64 %i) alwaysinline nounwind {
  %prim = call i1 @pith.list_plain(ptr %b)
  %n = call i64 @pith.list_len8(ptr %b)
  %in = icmp ult i64 %i, %n
  %ok = and i1 %prim, %in
  ret i1 %ok
}

; append in place when the list holds plain words and has a spare slot, which
; only a list of 8-byte elements ever has. anything else is the runtime's: a list
; that owns counts, one that has to grow, and a handle that is no list. every new
; list grows on its first push, so this call is a plain one and no cold copy that
; saves all registers.
define internal void @pith.list_push(i64 %l, i64 %v) alwaysinline nounwind {
  %b = call ptr @pith.list_base(i64 %l)
  %prim = call i1 @pith.list_plain(ptr %b)
  %n = call i64 @pith.list_len8(ptr %b)
  %cp = getelementptr i8, ptr %b, i64 {LIST_CAP}
  %c = load i64, ptr %cp, align 8, !tbaa !1
  %room = icmp ult i64 %n, %c
  %ok = and i1 %prim, %room
  br i1 %ok, label %f, label %s, !prof !9
f:
  %d = call ptr @pith.list_data(ptr %b)
  %e = getelementptr inbounds i64, ptr %d, i64 %n
  store i64 %v, ptr %e, align 8, !tbaa !2
  %n1 = add nuw nsw i64 %n, 1
  %lp = getelementptr i8, ptr %b, i64 {LIST_LEN}
  store i64 %n1, ptr %lp, align 8, !tbaa !1
  ret void
s:
  call void @pith_list_push_value(i64 %l, i64 %v)
  ret void
}

; the address and the count of a bytes value's elements, null and 0 for a handle
; that is none. neither changes while something holds the value, so a view taken
; when a variable is set is good for as long as the variable keeps it.
define internal {ptr, i64} @pith.bytes_view(i64 %h) alwaysinline nounwind {
  %b = call ptr @pith.header(i64 %h, i64 {BYTES_HANDLE_ALIGN}, i64 {BYTES_MAGIC_OFFSET}, i32 {BYTES_MAGIC})
  %lp = getelementptr i8, ptr %b, i64 {BYTES_LEN}
  %n = load i64, ptr %lp, align 8, !tbaa !1, !range !8
  %dp = getelementptr i8, ptr %b, i64 {BYTES_PTR}
  %d = load ptr, ptr %dp, align 8, !tbaa !1
  %r0 = insertvalue {ptr, i64} undef, ptr %d, 0
  %r1 = insertvalue {ptr, i64} %r0, i64 %n, 1
  ret {ptr, i64} %r1
}
define internal i64 @pith.bytes_get({ptr, i64} %w, i64 %h, i64 %i) alwaysinline nounwind {
  %d = extractvalue {ptr, i64} %w, 0
  %n = extractvalue {ptr, i64} %w, 1
  %in = icmp ult i64 %i, %n
  br i1 %in, label %f, label %s
f:
  %e = getelementptr inbounds i8, ptr %d, i64 %i
  %v = load i8, ptr %e, align 1, !tbaa !2
  %z = zext i8 %v to i64
  ret i64 %z
s:
  ret i64 0
}
define internal i64 @pith.bytes_get_strict({ptr, i64} %w, i64 %h, i64 %i) alwaysinline nounwind {
  %d = extractvalue {ptr, i64} %w, 0
  %n = extractvalue {ptr, i64} %w, 1
  %in = icmp ult i64 %i, %n
  br i1 %in, label %f, label %s, !prof !9
f:
  %e = getelementptr inbounds i8, ptr %d, i64 %i
  %v = load i8, ptr %e, align 1, !tbaa !2
  %z = zext i8 %v to i64
  ret i64 %z
s:
  %r = call preserve_allcc i64 @cold.pith_bytes_get_strict(i64 %h, i64 %i) cold memory(read, inaccessiblemem: readwrite), !tbaa !21
  ret i64 %r
}
define internal i64 @pith.bytes_read_word({ptr, i64} %w, i64 %h, i64 %o, i64 %c) alwaysinline nounwind {
  %d = extractvalue {ptr, i64} %w, 0
  %n = extractvalue {ptr, i64} %w, 1
  %n7 = call i64 @llvm.usub.sat.i64(i64 %n, i64 7)
  %in = icmp ult i64 %o, %n7
  %c1 = sub i64 %c, 1
  %cok = icmp ult i64 %c1, 8
  %ok = and i1 %in, %cok
  br i1 %ok, label %f, label %s
f:
  %e = getelementptr inbounds i8, ptr %d, i64 %o
  %v = load i64, ptr %e, align 1, !tbaa !2
  %sp = sub i64 8, %c
  %sh = shl i64 %sp, 3
  %m = lshr i64 -1, %sh
  %z = and i64 %v, %m
  ret i64 %z
s:
  %r = call i64 @pith_bytes_read_word(i64 %h, i64 %o, i64 %c), !tbaa !21
  ret i64 %r
}
declare i64 @llvm.usub.sat.i64(i64, i64)

; {the 16 bytes at %o, whether they and %ok0 are there}
define internal {<16 x i8>, i1} @pith.bytes_chunk({ptr, i64} %w, i64 %o, i1 %ok0) alwaysinline nounwind {
  %d = extractvalue {ptr, i64} %w, 0
  %n = extractvalue {ptr, i64} %w, 1
  %n15 = call i64 @llvm.usub.sat.i64(i64 %n, i64 15)
  %in = icmp ult i64 %o, %n15
  %ok = and i1 %in, %ok0
  br i1 %ok, label %f, label %s, !prof !9
f:
  %e = getelementptr inbounds i8, ptr %d, i64 %o
  %v = load <16 x i8>, ptr %e, align 1, !tbaa !2
  %r0 = insertvalue {<16 x i8>, i1} {<16 x i8> undef, i1 true}, <16 x i8> %v, 0
  ret {<16 x i8>, i1} %r0
s:
  ret {<16 x i8>, i1} {<16 x i8> zeroinitializer, i1 false}
}
define internal <16 x i8> @pith.splat(i64 %b) alwaysinline nounwind {
  %t = trunc i64 %b to i8
  %i = insertelement <16 x i8> undef, i8 %t, i64 0
  %s = shufflevector <16 x i8> %i, <16 x i8> undef, <16 x i32> zeroinitializer
  ret <16 x i8> %s
}
define internal i64 @pith.bytes_mask_eq16({ptr, i64} %w, i64 %h, i64 %o, i64 %b) alwaysinline nounwind {
  %bok = icmp ule i64 %b, 255
  %c = call {<16 x i8>, i1} @pith.bytes_chunk({ptr, i64} %w, i64 %o, i1 %bok)
  %ok = extractvalue {<16 x i8>, i1} %c, 1
  br i1 %ok, label %f, label %s, !prof !9
f:
  %v = extractvalue {<16 x i8>, i1} %c, 0
  %sp = call <16 x i8> @pith.splat(i64 %b)
  %q = icmp eq <16 x i8> %v, %sp
  %m = bitcast <16 x i1> %q to i16
  %z = zext i16 %m to i64
  ret i64 %z
s:
  %r = call preserve_allcc i64 @cold.pith_bytes_mask_eq16(i64 %h, i64 %o, i64 %b) cold, !tbaa !21
  ret i64 %r
}
; the same for the 16 bytes at %p
define internal i64 @pith.mask_eq16(i64 %p, i64 %b) alwaysinline nounwind {
  %a = inttoptr i64 %p to ptr
  %v = load <16 x i8>, ptr %a, align 1
  %sp = call <16 x i8> @pith.splat(i64 %b)
  %q = icmp eq <16 x i8> %v, %sp
  %m = bitcast <16 x i1> %q to i16
  %z = zext i16 %m to i64
  ret i64 %z
}
; which of the 16 bytes of two words json escapes: a control byte, a quote or a backslash.
define internal i64 @pith.json_mask16(i64 %low, i64 %high) alwaysinline nounwind {
  %w0 = insertelement <2 x i64> undef, i64 %low, i64 0
  %w1 = insertelement <2 x i64> %w0, i64 %high, i64 1
  %v = bitcast <2 x i64> %w1 to <16 x i8>
  %control = icmp ult <16 x i8> %v, splat (i8 32)
  %quote = icmp eq <16 x i8> %v, splat (i8 34)
  %backslash = icmp eq <16 x i8> %v, splat (i8 92)
  %a0 = or <16 x i1> %control, %quote
  %a1 = or <16 x i1> %a0, %backslash
  %m = bitcast <16 x i1> %a1 to i16
  %z = zext i16 %m to i64
  ret i64 %z
}
; how long a text is if llvm knows it, or -1. it knows a short literal once the functions that
; pass it on are inlined. `llvm.objectsize` is -1 for a text that is only known when the program
; runs.
define internal i64 @pith.known_length(i64 %s) alwaysinline nounwind {
  %t = inttoptr i64 %s to ptr
  %size = call i64 @llvm.objectsize.i64.p0(ptr %t, i1 false, i1 true, i1 false)
  %known = icmp ule i64 %size, 24
  br i1 %known, label %k, label %n
k:
  %mp = getelementptr i8, ptr %t, i64 -16
  %m = load i32, ptr %mp, align 4, !tbaa !26
  %mok = icmp eq i32 %m, {CSTRING_STATIC_MAGIC}
  %np = getelementptr i8, ptr %t, i64 -8
  %len = load i64, ptr %np, align 8, !tbaa !26
  %within = icmp ult i64 %len, %size
  %ok = and i1 %mok, %within
  %r = select i1 %ok, i64 %len, i64 -1
  ret i64 %r
n:
  ret i64 -1
}
define internal i64 @pith.bytes_mask_lt16({ptr, i64} %w, i64 %h, i64 %o, i64 %b) alwaysinline nounwind {
  %b1 = sub i64 %b, 1
  %bok = icmp ult i64 %b1, 255
  %c = call {<16 x i8>, i1} @pith.bytes_chunk({ptr, i64} %w, i64 %o, i1 %bok)
  %ok = extractvalue {<16 x i8>, i1} %c, 1
  br i1 %ok, label %f, label %s, !prof !9
f:
  %v = extractvalue {<16 x i8>, i1} %c, 0
  %sp = call <16 x i8> @pith.splat(i64 %b)
  %q = icmp ult <16 x i8> %v, %sp
  %m = bitcast <16 x i1> %q to i16
  %z = zext i16 %m to i64
  ret i64 %z
s:
  %r = call preserve_allcc i64 @cold.pith_bytes_mask_lt16(i64 %h, i64 %o, i64 %b) cold, !tbaa !21
  ret i64 %r
}
define internal i64 @pith.bytes_mask_any4_16({ptr, i64} %w, i64 %h, i64 %o, i64 %b0, i64 %b1, i64 %b2, i64 %b3) alwaysinline nounwind {
  %o1 = or i64 %b0, %b1
  %o2 = or i64 %b2, %b3
  %o3 = or i64 %o1, %o2
  %bok = icmp ule i64 %o3, 255
  %c = call {<16 x i8>, i1} @pith.bytes_chunk({ptr, i64} %w, i64 %o, i1 %bok)
  %ok = extractvalue {<16 x i8>, i1} %c, 1
  br i1 %ok, label %f, label %s, !prof !9
f:
  %v = extractvalue {<16 x i8>, i1} %c, 0
  %s0 = call <16 x i8> @pith.splat(i64 %b0)
  %s1 = call <16 x i8> @pith.splat(i64 %b1)
  %s2 = call <16 x i8> @pith.splat(i64 %b2)
  %s3 = call <16 x i8> @pith.splat(i64 %b3)
  %q0 = icmp eq <16 x i8> %v, %s0
  %q1 = icmp eq <16 x i8> %v, %s1
  %q2 = icmp eq <16 x i8> %v, %s2
  %q3 = icmp eq <16 x i8> %v, %s3
  %a = or <16 x i1> %q0, %q1
  %b = or <16 x i1> %q2, %q3
  %q = or <16 x i1> %a, %b
  %m = bitcast <16 x i1> %q to i16
  %z = zext i16 %m to i64
  ret i64 %z
s:
  %r = call preserve_allcc i64 @cold.pith_bytes_mask_any4_16(i64 %h, i64 %o, i64 %b0, i64 %b1, i64 %b2, i64 %b3) cold, !tbaa !21
  ret i64 %r
}

define internal i1 @pith.is_buffer(i64 %h) alwaysinline nounwind {
  %ok = call i1 @pith.addressable(i64 %h, i64 {BUF_HANDLE_ALIGN})
  br i1 %ok, label %c, label %n, !prof !9
c:
  %p = inttoptr i64 %h to ptr
  %mp = getelementptr i8, ptr %p, i64 {BUF_MAGIC_OFFSET}
  %m = load i32, ptr %mp, align 4, !tbaa !18
  %q = icmp eq i32 %m, {BUF_MAGIC}
  ret i1 %q
n:
  ret i1 false
}
define internal i64 @pith.buffer_len(i64 %h) alwaysinline nounwind {
  %ok = call i1 @pith.is_buffer(i64 %h)
  br i1 %ok, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %h to ptr
  %lp = getelementptr i8, ptr %p, i64 {BUF_LEN}
  %n = load i64, ptr %lp, align 8, !tbaa !18
  ret i64 %n
s:
  %r = call preserve_allcc i64 @cold.pith_byte_buffer_len(i64 %h) cold, !tbaa !21
  ret i64 %r
}
define internal i64 @pith.buffer_write_byte(i64 %h, i64 %v) alwaysinline nounwind {
  %ok0 = call i1 @pith.is_buffer(i64 %h)
  %vok = icmp ule i64 %v, 255
  %ok = and i1 %ok0, %vok
  br i1 %ok, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %h to ptr
  %lp = getelementptr i8, ptr %p, i64 {BUF_LEN}
  %n = load i64, ptr %lp, align 8, !tbaa !18
  %cp = getelementptr i8, ptr %p, i64 {BUF_CAP}
  %c = load i64, ptr %cp, align 8, !tbaa !18
  %room = icmp ult i64 %n, %c
  br i1 %room, label %w, label %s, !prof !9
w:
  %dp = getelementptr i8, ptr %p, i64 {BUF_PTR}
  %d = load ptr, ptr %dp, align 8, !tbaa !18
  %e = getelementptr inbounds i8, ptr %d, i64 %n
  %b = trunc i64 %v to i8
  store i8 %b, ptr %e, align 1, !tbaa !2
  %n1 = add i64 %n, 1
  store i64 %n1, ptr %lp, align 8, !tbaa !18
  ret i64 1
s:
  %r = call preserve_allcc i64 @cold.pith_byte_buffer_write_byte(i64 %h, i64 %v) cold, !tbaa !21
  ret i64 %r
}

; the store always writes 8 bytes, so it needs room for 8 whatever the count.
define internal i64 @pith.buffer_write_word(i64 %h, i64 %v, i64 %count) alwaysinline nounwind {
  %ok0 = call i1 @pith.is_buffer(i64 %h)
  %c0 = sub i64 %count, 1
  %cok = icmp ult i64 %c0, 8
  %ok = and i1 %ok0, %cok
  br i1 %ok, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %h to ptr
  %lp = getelementptr i8, ptr %p, i64 {BUF_LEN}
  %n = load i64, ptr %lp, align 8, !tbaa !18
  %cp = getelementptr i8, ptr %p, i64 {BUF_CAP}
  %c = load i64, ptr %cp, align 8, !tbaa !18
  %spare = sub i64 %c, %n
  %room = icmp uge i64 %spare, 8
  br i1 %room, label %w, label %s, !prof !9
w:
  %dp = getelementptr i8, ptr %p, i64 {BUF_PTR}
  %d = load ptr, ptr %dp, align 8, !tbaa !18
  %e = getelementptr inbounds i8, ptr %d, i64 %n
  store i64 %v, ptr %e, align 1, !tbaa !2
  %n1 = add i64 %n, %count
  store i64 %n1, ptr %lp, align 8, !tbaa !18
  ret i64 1
s:
  %r = call preserve_allcc i64 @cold.pith_byte_buffer_write_word(i64 %h, i64 %v, i64 %count) cold, !tbaa !21
  ret i64 %r
}

; append a number of up to four digits and give back a flag and its length. the runtime
; writes any other number. see `four_digits` in the runtime.
define internal {i64, i64} @pith.buffer_write_int(i64 %h, i64 %v) alwaysinline nounwind {
  %ok0 = call i1 @pith.is_buffer(i64 %h)
  %small = icmp ult i64 %v, 10000
  %ok = and i1 %ok0, %small
  br i1 %ok, label %f, label %s
f:
  %p = inttoptr i64 %h to ptr
  %lp = getelementptr i8, ptr %p, i64 {BUF_LEN}
  %n = load i64, ptr %lp, align 8, !tbaa !18
  %cp = getelementptr i8, ptr %p, i64 {BUF_CAP}
  %c = load i64, ptr %cp, align 8, !tbaa !18
  %spare = sub i64 %c, %n
  %room = icmp uge i64 %spare, 4
  br i1 %room, label %w, label %s, !prof !9
w:
  %v0 = trunc i64 %v to i32
  %h0 = mul i32 %v0, 5243
  %hundreds = lshr i32 %h0, 19
  %h1 = mul i32 %hundreds, 100
  %ones = sub i32 %v0, %h1
  %ones1 = shl i32 %ones, 16
  %pairs = or i32 %hundreds, %ones1
  %t0 = mul i32 %pairs, 103
  %t1 = lshr i32 %t0, 10
  %tens = and i32 %t1, 983055
  %t2 = mul i32 %tens, 10
  %units = sub i32 %pairs, %t2
  %units1 = shl i32 %units, 8
  %digits = or i32 %tens, %units1
  ; the bytes of the leading zeros go, but for the last digit
  %last = or i32 %digits, -2147483648
  %z = call i32 @llvm.cttz.i32(i32 %last, i1 true)
  %zb = and i32 %z, 24
  %ascii = add i32 %digits, 808464432
  %text = lshr i32 %ascii, %zb
  %dp = getelementptr i8, ptr %p, i64 {BUF_PTR}
  %d = load ptr, ptr %dp, align 8, !tbaa !18
  %e = getelementptr inbounds i8, ptr %d, i64 %n
  store i32 %text, ptr %e, align 1, !tbaa !2
  %gone = lshr i32 %z, 3
  %count = sub i32 4, %gone
  %written = zext i32 %count to i64
  %n1 = add i64 %n, %written
  store i64 %n1, ptr %lp, align 8, !tbaa !18
  %r1 = insertvalue {i64, i64} {i64 1, i64 undef}, i64 %written, 1
  ret {i64, i64} %r1
s:
  %r = call {i64, i64} @pith_byte_buffer_write_int(i64 %h, i64 %v), !tbaa !21
  ret {i64, i64} %r
}
declare i32 @llvm.cttz.i32(i32, i1 immarg)

; the top bit of the first byte in a word that json escapes, and maybe of bytes after it.
; see `json_escapes` in the runtime.
define internal i64 @pith.json_escapes(i64 %w) alwaysinline nounwind {
  %control = sub i64 %w, 2314885530818453536
  %q0 = xor i64 %w, 2459565876494606882
  %quote = sub i64 %q0, 72340172838076673
  %b0 = xor i64 %w, 6655295901103053916
  %backslash = sub i64 %b0, 72340172838076673
  %a0 = or i64 %control, %quote
  %a1 = or i64 %a0, %backslash
  %ascii = xor i64 %w, -1
  %a2 = and i64 %a1, %ascii
  %r = and i64 %a2, -9187201950435737472
  ret i64 %r
}
; append a text the way json writes it. most keys are literals of 1 to 16 bytes, and once
; the functions that pass one on are inlined, llvm works out all of this but the stores.
; `llvm.objectsize` tells such a literal from a text that is only known when the program
; runs: its size is -1 for that, and the runtime writes it.
define internal i64 @pith.buffer_write_json_text(i64 %h, i64 %s, i64 %lead, i64 %lead_n, i64 %trail, i64 %trail_n) alwaysinline nounwind {
  %t = inttoptr i64 %s to ptr
  %size = call i64 @llvm.objectsize.i64.p0(ptr %t, i1 false, i1 true, i1 false)
  %known = icmp ule i64 %size, 24
  br i1 %known, label %k, label %s0
k:
  %mp = getelementptr i8, ptr %t, i64 -16
  %m = load i32, ptr %mp, align 4, !tbaa !26
  %mok = icmp eq i32 %m, {CSTRING_STATIC_MAGIC}
  %np = getelementptr i8, ptr %t, i64 -8
  %n = load i64, ptr %np, align 8, !tbaa !26
  %short = icmp ule i64 %n, 16
  %some = icmp ne i64 %n, 0
  %within = icmp ult i64 %n, %size
  %n_ok0 = and i1 %short, %some
  %n_ok = and i1 %n_ok0, %within
  %head_ok = and i1 %mok, %n_ok
  br i1 %head_ok, label %t0, label %s0
t0:
  ; the last 8 bytes of the text. a shorter one is read with the end of its header, which
  ; is then shifted out.
  %past = sub i64 %n, 8
  %is_word = icmp uge i64 %n, 8
  %last = getelementptr i8, ptr %t, i64 %past
  %w1 = load i64, ptr %last, align 1, !tbaa !26
  %bits = shl i64 %n, 3
  %pad0 = sub i64 64, %bits
  %pad = select i1 %is_word, i64 0, i64 %pad0
  %tail = lshr i64 %w1, %pad
  %first = select i1 %is_word, ptr %t, ptr %last
  %w0 = load i64, ptr %first, align 1, !tbaa !26
  %head = lshr i64 %w0, %pad
  ; what fills up a short word is not escaped
  %fill0 = shl i64 -1, %bits
  %fill = select i1 %is_word, i64 0, i64 %fill0
  %head1 = or i64 %head, %fill
  %tail1 = or i64 %tail, %fill
  %x0 = call i64 @pith.json_escapes(i64 %head1)
  %x1 = call i64 @pith.json_escapes(i64 %tail1)
  %x = or i64 %x0, %x1
  %plain = icmp eq i64 %x, 0
  %lead_ok = icmp ule i64 %lead_n, 8
  %trail_ok = icmp ule i64 %trail_n, 8
  %k1 = and i1 %plain, %lead_ok
  %k2 = and i1 %k1, %trail_ok
  br i1 %k2, label %a, label %s0
a:
  %ok = call i1 @pith.is_buffer(i64 %h)
  br i1 %ok, label %f, label %s0, !prof !9
f:
  %p = inttoptr i64 %h to ptr
  %lp = getelementptr i8, ptr %p, i64 {BUF_LEN}
  %from = load i64, ptr %lp, align 8, !tbaa !18
  %cp = getelementptr i8, ptr %p, i64 {BUF_CAP}
  %c = load i64, ptr %cp, align 8, !tbaa !18
  %spare = sub i64 %c, %from
  %room = icmp uge i64 %spare, 32
  br i1 %room, label %w, label %s0, !prof !9
w:
  %dp = getelementptr i8, ptr %p, i64 {BUF_PTR}
  %d = load ptr, ptr %dp, align 8, !tbaa !18
  %e = getelementptr inbounds i8, ptr %d, i64 %from
  store i64 %lead, ptr %e, align 1, !tbaa !2
  %to = getelementptr inbounds i8, ptr %e, i64 %lead_n
  store i64 %head, ptr %to, align 1, !tbaa !2
  %tail_at = select i1 %is_word, i64 %past, i64 0
  %to2 = getelementptr inbounds i8, ptr %to, i64 %tail_at
  store i64 %tail, ptr %to2, align 1, !tbaa !2
  %to3 = getelementptr inbounds i8, ptr %to, i64 %n
  store i64 %trail, ptr %to3, align 1, !tbaa !2
  %end = add i64 %n, %trail_n
  %written = add i64 %lead_n, %end
  %len = add i64 %from, %written
  store i64 %len, ptr %lp, align 8, !tbaa !18
  ret i64 %written
s0:
  %r = call i64 @pith_byte_buffer_write_json_text(i64 %h, i64 %s, i64 %lead, i64 %lead_n, i64 %trail, i64 %trail_n), !tbaa !21
  ret i64 %r
}
declare i64 @llvm.objectsize.i64.p0(ptr, i1 immarg, i1 immarg, i1 immarg)

; the same for a string, which grows in place only while its variable is being
; set. one without a header is measured by the zero byte at its end.
define internal {ptr, i64} @pith.str_view(i64 %s) alwaysinline nounwind {
  %ok = call i1 @pith.addressable(i64 %s, i64 8)
  %p = inttoptr i64 %s to ptr
  %b = select i1 %ok, ptr %p, ptr getelementptr inbounds (i8, ptr @PITH_INVALID_HANDLE_SENTINEL, i64 32), !prof !9
  %mp = getelementptr i8, ptr %b, i64 -16
  %m = load i32, ptr %mp, align 4, !tbaa !26
  %mf = or i32 %m, 1
  %mok = icmp eq i32 %mf, {CSTRING_STATIC_MAGIC}
  br i1 %mok, label %f, label %s0, !prof !9
f:
  %lp = getelementptr i8, ptr %b, i64 -8
  %n = load i64, ptr %lp, align 8, !tbaa !26, !range !8
  br label %done
s0:
  %n0 = call range(i64 0, 9223372036854775807) i64 @pith_cstring_len(i64 %s) willreturn memory(read), !tbaa !21
  br label %done
done:
  %len = phi i64 [ %n, %f ], [ %n0, %s0 ]
  %r0 = insertvalue {ptr, i64} undef, ptr %p, 0
  %r1 = insertvalue {ptr, i64} %r0, i64 %len, 1
  ret {ptr, i64} %r1
}
define internal i64 @pith.str_byte({ptr, i64} %w, i64 %s, i64 %i, ptr %slow) alwaysinline nounwind {
  %b = extractvalue {ptr, i64} %w, 0
  %n = extractvalue {ptr, i64} %w, 1
  %in = icmp ult i64 %i, %n
  br i1 %in, label %f, label %sl, !prof !9
f:
  %e = getelementptr inbounds i8, ptr %b, i64 %i
  %v = load i8, ptr %e, align 1, !tbaa !2
  %z = zext i8 %v to i64
  ret i64 %z
sl:
  %r = call range(i64 -1, 256) i64 %slow(i64 %s, i64 %i) nounwind memory(read, inaccessiblemem: readwrite), !tbaa !21
  ret i64 %r
}
define internal i64 @pith.str_eq_lit(i64 %s, i64 %lit, i8 %b0, i8 %b1) alwaysinline nounwind {
  %z = icmp eq i64 %s, 0
  br i1 %z, label %no, label %a
a:
  %p = inttoptr i64 %s to ptr
  %c0 = load i8, ptr %p, align 1, !tbaa !2
  %q0 = icmp eq i8 %c0, %b0
  br i1 %q0, label %b, label %no
b:
  %e0 = icmp eq i8 %b0, 0
  br i1 %e0, label %same, label %c
c:
  %p1 = getelementptr i8, ptr %p, i64 1
  %c1 = load i8, ptr %p1, align 1, !tbaa !2
  %q1 = icmp eq i8 %c1, %b1
  br i1 %q1, label %same, label %no
same:
  %sm = icmp eq i64 %s, %lit
  br i1 %sm, label %yes, label %slow
slow:
  %r = call i64 @pith_cstring_eq(i64 %s, i64 %lit) memory(read), !tbaa !21
  ret i64 %r
yes:
  ret i64 1
no:
  ret i64 0
}

; the value of an enum variant without fields. see `unit_variant.rs` in the runtime.
define internal i64 @pith.unit_variant(i64 %tag) alwaysinline nounwind {
  %known = icmp ult i64 %tag, {UNIT_VARIANTS}
  br i1 %known, label %t, label %s, !prof !9
t:
  %p = getelementptr inbounds [{UNIT_VARIANTS} x [{UNIT_VARIANT_SIZE} x i8]], ptr @PITH_UNIT_VARIANTS, i64 0, i64 %tag, i64 {STRUCT_HEADER}
  %v = ptrtoint ptr %p to i64
  ret i64 %v
s:
  %r = call i64 @pith_unit_variant(i64 %tag)
  ret i64 %r
}
define internal i1 @pith.struct_local(i64 %o, i8 %mask) alwaysinline nounwind {
  %ok = call i1 @pith.addressable(i64 %o, i64 8)
  %sw = load i8, ptr @PITH_RUNTIME_SWITCHES, align 1, !tbaa !7, !invariant.load !10
  %sm = and i8 %sw, %mask
  %sok = icmp eq i8 %sm, {LOCAL_COUNTS}
  %pre = and i1 %ok, %sok
  br i1 %pre, label %h, label %n, !prof !9
h:
  %p = inttoptr i64 %o to ptr
  %mp = getelementptr i8, ptr %p, i64 {STRUCT_MAGIC_FROM_DATA}
  %m = load i32, ptr %mp, align 4, !tbaa !4
  %mok = icmp eq i32 %m, {STRUCT_MAGIC}
  %fp = getelementptr i8, ptr %p, i64 {STRUCT_FLAGS_FROM_DATA}
  %f = load i32, ptr %fp, align 4, !tbaa !4
  %bad = and i32 %f, {STRUCT_BAD_FLAGS}
  %fok = icmp eq i32 %bad, 0
  %r = and i1 %mok, %fok
  ret i1 %r
n:
  ret i1 false
}
define internal void @pith.struct_retain(i64 %o) alwaysinline nounwind {
  %l = call i1 @pith.struct_local(i64 %o, i8 {RETAIN_MASK})
  br i1 %l, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %o to ptr
  %cp = getelementptr i8, ptr %p, i64 {STRUCT_STRONG_FROM_DATA}
  %c = load i32, ptr %cp, align 4, !tbaa !5
  %c1 = sub i32 %c, 1
  %ok = icmp ult i32 %c1, 2147483646
  br i1 %ok, label %w, label %s, !prof !9
w:
  %n = add i32 %c, 1
  store i32 %n, ptr %cp, align 4, !tbaa !5
  ret void
s:
  call preserve_allcc void @cold.pith_struct_retain(i64 %o) cold, !tbaa !21
  ret void
}
define internal void @pith.struct_release(i64 %o) alwaysinline nounwind {
  %z = icmp eq i64 %o, 0
  br i1 %z, label %d, label %a
a:
  %l = call i1 @pith.struct_local(i64 %o, i8 {RELEASE_MASK})
  br i1 %l, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %o to ptr
  %cp = getelementptr i8, ptr %p, i64 {STRUCT_STRONG_FROM_DATA}
  %c = load i32, ptr %cp, align 4, !tbaa !5
  %c2 = sub i32 %c, 2
  %ok = icmp ult i32 %c2, 2147483646
  br i1 %ok, label %w, label %s
w:
  %n = sub i32 %c, 1
  store i32 %n, ptr %cp, align 4, !tbaa !5
  ret void
s:
  call void @pith_struct_release(i64 %o)
  ret void
d:
  ret void
}
; `new` marks a struct the runtime has just returned.
define internal void @pith.struct_set_dtor(i64 %o, i64 %d, i1 %new) alwaysinline nounwind {
  br i1 %new, label %w, label %t
t:
  %ok = call i1 @pith.addressable(i64 %o, i64 8)
  br i1 %ok, label %c, label %e
c:
  %p = inttoptr i64 %o to ptr
  %mp = getelementptr i8, ptr %p, i64 {STRUCT_MAGIC_FROM_DATA}
  %m = load i32, ptr %mp, align 4, !tbaa !4
  %mok = icmp eq i32 %m, {STRUCT_MAGIC}
  br i1 %mok, label %w, label %e
w:
  %np = inttoptr i64 %o to ptr
  %dp = getelementptr i8, ptr %np, i64 {STRUCT_DTOR_FROM_DATA}
  store i64 %d, ptr %dp, align 8, !tbaa !4
  br label %e
e:
  ret void
}
; a weak field of a struct no other thread can reach needs no lock.
define internal i64 @pith.weak_load(i64 %o, i64 %off) alwaysinline nounwind {
  %l = call i1 @pith.struct_local(i64 %o, i8 {RETAIN_MASK})
  br i1 %l, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %o to ptr
  %fp = getelementptr i8, ptr %p, i64 %off
  %t = load i64, ptr %fp, align 8, !tbaa !3
  %u = call i64 @pith_struct_weak_upgrade(i64 %t)
  ret i64 %u
s:
  %r = call i64 @pith_struct_weak_load_field(i64 %o, i64 %off)
  ret i64 %r
}
define internal void @pith.weak_store(i64 %o, i64 %off, i64 %v) alwaysinline nounwind {
  %l = call i1 @pith.struct_local(i64 %o, i8 {RETAIN_MASK})
  br i1 %l, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %o to ptr
  %fp = getelementptr i8, ptr %p, i64 %off
  %old = load i64, ptr %fp, align 8, !tbaa !3
  store i64 %v, ptr %fp, align 8, !tbaa !3
  %z = icmp eq i64 %old, 0
  br i1 %z, label %d, label %r
r:
  call void @pith_struct_weak_release(i64 %old)
  ret void
s:
  call void @pith_struct_weak_store_field(i64 %o, i64 %off, i64 %v)
  ret void
d:
  ret void
}
; a release that skips a null handle, which is what a variable holds before its
; first value.
define internal void @pith.release(i64 %h, ptr %f) alwaysinline nounwind {
  %z = icmp eq i64 %h, 0
  br i1 %z, label %d, label %r
r:
  call void %f(i64 %h)
  ret void
d:
  ret void
}
; the same for handles that are seldom null: only a constant is worth testing.
define internal void @pith.release_const(i64 %h, ptr %f) alwaysinline nounwind {
  %k = call i1 @llvm.is.constant.i64(i64 %h)
  %n = icmp eq i64 %h, 0
  %z = and i1 %k, %n
  br i1 %z, label %d, label %r, !prof !0
r:
  call void %f(i64 %h)
  ret void
d:
  ret void
}
; whether a string's count may be updated in place: no switch wants to see the
; update, and no second thread was ever started.
define internal i1 @pith.str_plain() alwaysinline nounwind {
  %sw = load i8, ptr @PITH_RUNTIME_SWITCHES, align 1, !tbaa !7, !invariant.load !10
  %sm = and i8 %sw, {STRING_HOOKS}
  %quiet = icmp eq i8 %sm, 0
  %al = load atomic i8, ptr @PITH_ALONE monotonic, align 1, !tbaa !7
  %alone = icmp ne i8 %al, 0
  %r = and i1 %quiet, %alone
  ret i1 %r
}
; whether an addressable string is on the heap. a literal has no count.
define internal i1 @pith.str_counted(i64 %s) alwaysinline nounwind {
  %p = inttoptr i64 %s to ptr
  %mp = getelementptr i8, ptr %p, i64 -16
  %m = load i32, ptr %mp, align 4, !tbaa !26
  %mok = icmp eq i32 %m, {CSTRING_MAGIC}
  ret i1 %mok
}
define internal void @pith.str_retain(i64 %s) alwaysinline nounwind {
  %ok = call i1 @pith.addressable(i64 %s, i64 8)
  br i1 %ok, label %a, label %d, !prof !9
a:
  %pl = call i1 @pith.str_plain()
  br i1 %pl, label %h, label %sl
h:
  %c = call i1 @pith.str_counted(i64 %s)
  br i1 %c, label %w, label %d
w:
  %p = inttoptr i64 %s to ptr
  %cp = getelementptr i8, ptr %p, i64 -12
  %n = load i32, ptr %cp, align 4, !tbaa !5
  %n1 = add i32 %n, 1
  store i32 %n1, ptr %cp, align 4, !tbaa !5
  ret void
sl:
  call void @pith_cstring_retain(i64 %s), !tbaa !21
  ret void
d:
  ret void
}
; the runtime frees a string whose last count goes away. that frees nothing the
; string could reach.
define internal void @pith.str_release(i64 %s) alwaysinline nounwind {
  %ok = call i1 @pith.addressable(i64 %s, i64 8)
  br i1 %ok, label %a, label %d, !prof !9
a:
  %pl = call i1 @pith.str_plain()
  br i1 %pl, label %h, label %sl
h:
  %c = call i1 @pith.str_counted(i64 %s)
  br i1 %c, label %w, label %d
w:
  %p = inttoptr i64 %s to ptr
  %cp = getelementptr i8, ptr %p, i64 -12
  %n = load i32, ptr %cp, align 4, !tbaa !5
  switch i32 %n, label %u [
    i32 1, label %last
    i32 0, label %sl
  ]
u:
  %n1 = sub i32 %n, 1
  store i32 %n1, ptr %cp, align 4, !tbaa !5
  ret void
last:
  call void @pith_cstring_release_last(i64 %s), !tbaa !27
  ret void
sl:
  call void @pith_cstring_release(i64 %s), !tbaa !27
  ret void
d:
  ret void
}
; read a header ahead of a loop that only gets to it past a branch, where llvm
; can't tell that reading early is safe. the empty asm keeps the reads alive.
define internal void @pith.touch_list(i64 %l) alwaysinline nounwind {
  %b = call ptr @pith.list_base(i64 %l)
  %n = call i64 @pith.list_len8(ptr %b)
  %d = call ptr @pith.list_data(ptr %b)
  call void asm sideeffect "", "r,r"(i64 %n, ptr %d) nounwind memory(none)
  ret void
}
define internal i64 @pith.abs(i64 %x) alwaysinline nounwind {
  %m = icmp eq i64 %x, -9223372036854775808
  br i1 %m, label %s, label %f, !prof !0
f:
  %r = call i64 @llvm.abs.i64(i64 %x, i1 false)
  ret i64 %r
s:
  %e = call preserve_allcc i64 @cold.pith_abs(i64 %x) cold
  ret i64 %e
}
; the runtime's order of tests, which decides what an empty range gives.
define internal i64 @pith.clamp(i64 %x, i64 %lo, i64 %hi) alwaysinline nounwind {
  %a = icmp slt i64 %x, %lo
  %b = icmp sgt i64 %x, %hi
  %u = select i1 %b, i64 %hi, i64 %x
  %r = select i1 %a, i64 %lo, i64 %u
  ret i64 %r
}
; what a PITH_QUARANTINE build asks before it touches a field: anything but a
; live struct goes to the runtime, which reports one that was freed.
define internal void @pith.quarantine(i64 %o) alwaysinline nounwind {
  %p = inttoptr i64 %o to ptr
  %mp = getelementptr i8, ptr %p, i64 {STRUCT_MAGIC_FROM_DATA}
  %m = load i32, ptr %mp, align 4
  %fp = getelementptr i8, ptr %p, i64 {STRUCT_FLAGS_FROM_DATA}
  %f = load i32, ptr %fp, align 4
  %foreign = icmp ne i32 %m, {STRUCT_MAGIC}
  %db = and i32 %f, {STRUCT_DEAD_MASK}
  %dead = icmp ne i32 %db, 0
  %bad = or i1 %foreign, %dead
  br i1 %bad, label %s, label %d, !prof !0
s:
  call void @pith_quarantine_check_struct(i64 %o)
  ret void
d:
  ret void
}
define internal void @pith.share_into(i64 %o, i64 %a, i64 %b) alwaysinline nounwind {
  %ok = call i1 @pith.addressable(i64 %o, i64 8)
  br i1 %ok, label %c, label %e
c:
  %p = inttoptr i64 %o to ptr
  %mp = getelementptr i8, ptr %p, i64 {STRUCT_MAGIC_FROM_DATA}
  %m = load i32, ptr %mp, align 4, !tbaa !4
  %mok = icmp eq i32 %m, {STRUCT_MAGIC}
  %fp = getelementptr i8, ptr %p, i64 {STRUCT_FLAGS_FROM_DATA}
  %f = load i32, ptr %fp, align 4, !tbaa !4
  %sh = and i32 %f, {STRUCT_SHARED_MASK}
  %shd = icmp ne i32 %sh, 0
  %go = and i1 %mok, %shd
  br i1 %go, label %w, label %e, !prof !0
w:
  call preserve_allcc void @cold.pith_share_into(i64 %o, i64 %a, i64 %b) cold
  br label %e
e:
  ret void
}

; `known` marks a closure the generated code can vouch for: the one it is
; running, or one it built on the stack.
define internal i1 @pith.is_closure(i64 %c, i1 %known) alwaysinline nounwind {
  br i1 %known, label %y, label %t
y:
  ret i1 true
t:
  %ok = call i1 @pith.addressable(i64 %c, i64 {CLOSURE_HANDLE_ALIGN})
  br i1 %ok, label %a, label %n, !prof !9
a:
  %p = inttoptr i64 %c to ptr
  %mp = getelementptr i8, ptr %p, i64 {CLOSURE_MAGIC_OFFSET}
  %m = load i32, ptr %mp, align 4, !tbaa !6
  %q = icmp eq i32 %m, {CLOSURE_MAGIC}
  ret i1 %q
n:
  ret i1 false
}
define internal ptr @pith.closure_fn(i64 %c, i1 %known) alwaysinline nounwind {
  %ok = call i1 @pith.is_closure(i64 %c, i1 %known)
  br i1 %ok, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %c to ptr
  %fp = getelementptr i8, ptr %p, i64 {CLOSURE_FUNC_PTR_OFFSET}
  %q = load ptr, ptr %fp, align 8, !tbaa !6
  %z = icmp eq ptr %q, null
  br i1 %z, label %t, label %r, !prof !0
r:
  ret ptr %q
t:
  call void {TRAP}
  unreachable
s:
  %v = call preserve_allcc i64 @cold.pith_closure_get_fn(i64 %c) cold, !tbaa !21
  %vp = inttoptr i64 %v to ptr
  ret ptr %vp
}
define internal i64 @pith.closure_get_env(i64 %c, i64 %i, i1 %known) alwaysinline nounwind {
  %ok0 = call i1 @pith.is_closure(i64 %c, i1 %known)
  %in = icmp ult i64 %i, {CLOSURE_ENV_SLOTS}
  %ok = and i1 %ok0, %in
  br i1 %ok, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %c to ptr
  %e = getelementptr i8, ptr %p, i64 {CLOSURE_ENV_OFFSET}
  %ep = getelementptr i64, ptr %e, i64 %i
  %v = load i64, ptr %ep, align 8, !tbaa !6
  ret i64 %v
s:
  %r = call preserve_allcc i64 @cold.pith_closure_get_env(i64 %c, i64 %i) cold, !tbaa !21
  ret i64 %r
}
define internal void @pith.closure_set_env(i64 %c, i64 %i, i64 %v, i1 %known) alwaysinline nounwind {
  %ok0 = call i1 @pith.is_closure(i64 %c, i1 %known)
  %in = icmp ult i64 %i, {CLOSURE_ENV_SLOTS}
  %ok = and i1 %ok0, %in
  br i1 %ok, label %f, label %s, !prof !9
f:
  %p = inttoptr i64 %c to ptr
  %e = getelementptr i8, ptr %p, i64 {CLOSURE_ENV_OFFSET}
  %ep = getelementptr i64, ptr %e, i64 %i
  store i64 %v, ptr %ep, align 8, !tbaa !6
  ret void
s:
  call preserve_allcc void @cold.pith_closure_set_env(i64 %c, i64 %i, i64 %v) cold
  ret void
}
define internal i64 @pith.float_to_int(double %f) alwaysinline nounwind {
  %a = fcmp oge double %f, 0xC3E0000000000000
  %b = fcmp olt double %f, 0x43E0000000000000
  %ok = and i1 %a, %b
  br i1 %ok, label %c, label %s, !prof !9
c:
  %v = fptosi double %f to i64
  ret i64 %v
s:
  %r = call preserve_allcc i64 @cold.pith_float_to_int(double %f) cold, !tbaa !21
  ret i64 %r
}

; the cold calls. each goes through a stub that saves every register, like the
; safepoint's, so a loop pays for one only when it takes it.
define internal preserve_allcc i64 @cold.pith_abs(i64 %a0) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_abs(i64 %a0)
  ret i64 %r
}
define internal preserve_allcc range(i64 0, 9223372036854775807) i64 @cold.pith_byte_buffer_len(i64 %a0) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_byte_buffer_len(i64 %a0)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_byte_buffer_write_word(i64 %a0, i64 %a1, i64 %a2) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_byte_buffer_write_word(i64 %a0, i64 %a1, i64 %a2)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_byte_buffer_write_byte(i64 %a0, i64 %a1) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_byte_buffer_write_byte(i64 %a0, i64 %a1)
  ret i64 %r
}
define internal preserve_allcc range(i64 0, 256) i64 @cold.pith_bytes_get_strict(i64 %a0, i64 %a1) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_bytes_get_strict(i64 %a0, i64 %a1)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_bytes_mask_any4_16(i64 %a0, i64 %a1, i64 %a2, i64 %a3, i64 %a4, i64 %a5) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_bytes_mask_any4_16(i64 %a0, i64 %a1, i64 %a2, i64 %a3, i64 %a4, i64 %a5)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_bytes_mask_eq16(i64 %a0, i64 %a1, i64 %a2) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_bytes_mask_eq16(i64 %a0, i64 %a1, i64 %a2)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_bytes_mask_lt16(i64 %a0, i64 %a1, i64 %a2) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_bytes_mask_lt16(i64 %a0, i64 %a1, i64 %a2)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_closure_get_env(i64 %a0, i64 %a1) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_closure_get_env(i64 %a0, i64 %a1)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_closure_get_fn(i64 %a0) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_closure_get_fn(i64 %a0)
  ret i64 %r
}
define internal preserve_allcc void @cold.pith_closure_set_env(i64 %a0, i64 %a1, i64 %a2) noinline cold nounwind nomerge "frame-pointer"="all" {
  call void @pith_closure_set_env(i64 %a0, i64 %a1, i64 %a2)
  ret void
}
define internal preserve_allcc i64 @cold.pith_float_to_int(double %a0) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_float_to_int(double %a0)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_list_get_value_strict(i64 %a0, i64 %a1) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_list_get_value_strict(i64 %a0, i64 %a1)
  ret i64 %r
}
define internal preserve_allcc range(i64 0, 9223372036854775807) i64 @cold.pith_list_len(i64 %a0) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_list_len(i64 %a0)
  ret i64 %r
}
define internal preserve_allcc i64 @cold.pith_runtime_error(i64 %a0) noinline cold nounwind nomerge "frame-pointer"="all" {
  %r = call i64 @pith_runtime_error(i64 %a0)
  ret i64 %r
}
define internal preserve_allcc void @cold.pith_share_into(i64 %a0, i64 %a1, i64 %a2) noinline cold nounwind nomerge "frame-pointer"="all" {
  call void @pith_share_into(i64 %a0, i64 %a1, i64 %a2)
  ret void
}
define internal preserve_allcc void @cold.pith_struct_retain(i64 %a0) noinline cold nounwind nomerge "frame-pointer"="all" {
  call void @pith_struct_retain(i64 %a0)
  ret void
}

; what each access touches. list, bytes and string headers stand apart from
; everything else, so a call that is known to leave them alone can say so with
; !21 and a loop around it still reads each header once. tbaa tags survive
; inlining, which alias scopes do not: inlining gives each copy new scopes.
!0 = !{!"branch_weights", i32 1, i32 1048575}
!9 = !{!"branch_weights", i32 1048575, i32 1}
!8 = !{i64 0, i64 9223372036854775807}
!10 = !{}
!24 = !{!"branch_weights", i32 511, i32 1}
!20 = !{!"pith"}
!11 = !{!"header", !20, i64 0}
!28 = !{!"not a list or bytes header", !20, i64 0}
!29 = !{!"string header", !28, i64 0}
!19 = !{!"not a header", !28, i64 0}
!12 = !{!"element", !19, i64 0}
!13 = !{!"field", !19, i64 0}
!14 = !{!"struct header", !19, i64 0}
!15 = !{!"count", !19, i64 0}
!16 = !{!"closure", !19, i64 0}
!17 = !{!"switch", !19, i64 0}
!22 = !{!"buffer", !19, i64 0}
!23 = !{!"global", !19, i64 0}
!25 = !{!23, !23, i64 0}
!1 = !{!11, !11, i64 0}
!2 = !{!12, !12, i64 0}
!3 = !{!13, !13, i64 0}
!4 = !{!14, !14, i64 0}
!5 = !{!15, !15, i64 0}
!6 = !{!16, !16, i64 0}
!7 = !{!17, !17, i64 0}
!18 = !{!22, !22, i64 0}
!21 = !{!19, !19, i64 0}
!30 = !{!"struct pool", !19, i64 0}
!31 = !{!30, !30, i64 0}
!32 = !{!"array", !19, i64 0}
!33 = !{!32, !32, i64 0}
; all the passes of a loop, one after another
!34 = !{!"llvm.loop.unroll.full"}
!26 = !{!29, !29, i64 0}
!27 = !{!28, !28, i64 0}
