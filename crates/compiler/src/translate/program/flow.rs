//! Direct forward edges between ascending segment bodies, plus opt-in
//! structured natural-loop lowering for native AOT mode.
use crate::translate::{
    abi,
    cond::emit_cond,
    emit::EmitCtx,
    emit_helpers::{i32c, local_get, local_set, reg, Seq},
    layout::{NEXT, T1},
};
use crate::wasm::{leb::uleb, opcodes::Op};
use crate::x86::types::{Insn, Mnem};

/// Open Wasm control-flow labels maintained while emitting structured regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Label {
    Exit,
    Top,
    /// Block whose END enters segment `entry_id` (covering `entry_id..=end_id`).
    Seg(i32, i32),
    LoopHeader(i32),
}

/// Recursive tree of single segments and properly-nested single-entry natural loops.
#[derive(Clone, Debug)]
pub(super) enum RegionItem {
    Seg(i32),
    Loop {
        header: i32,
        end: i32,
        children: Vec<RegionItem>,
    },
}

impl RegionItem {
    pub(super) fn entry_id(&self) -> i32 {
        match self {
            Self::Seg(id) => *id,
            Self::Loop { header, .. } => *header,
        }
    }

    pub(super) fn end_id(&self) -> i32 {
        match self {
            Self::Seg(id) => *id,
            Self::Loop { end, .. } => *end,
        }
    }

    pub(super) fn is_multi_seg_loop(&self) -> bool {
        matches!(self, Self::Loop { header, end, .. } if header < end)
    }
}

/// Discover properly-nested natural loops over segment IDs `0..count`.
///
/// Note: `split_blocks` often duplicates loop-header instructions into the
/// preceding pre-header block so the pre-header branches directly into `h+1..=t`.
/// Because `emit_region_dispatcher` routes any interior `NEXT` cleanly through
/// arbitrary loop nesting levels, both pre-header-overlapped loops and
/// irreducible entries remain 100% sound while every loop backedge lowers to a
/// direct Wasm `br`/`br_if $loop_h`.
pub(super) fn build_loop_regions(
    count: usize,
    _entry_id: i32,
    edges: &[(i32, i32)],
) -> Vec<RegionItem> {
    if count == 0 {
        return Vec::new();
    }
    let n = count as i32;
    let mut candidates: Vec<(i32, i32)> = Vec::new();
    for h in 0..n {
        let Some(t) = edges
            .iter()
            .filter(|&&(s, d)| d == h && s >= h && s < n)
            .map(|&(s, _)| s)
            .max()
        else {
            continue;
        };
        candidates.push((h, t));
    }

    let mut accepted: Vec<(i32, i32)> = Vec::new();
    for (h, t) in candidates {
        let conflicts = accepted.iter().any(|&(ah, at)| {
            let disjoint = t < ah || h > at;
            let inside = ah < h && t <= at;
            let enclosing = h < ah && at <= t;
            !(disjoint || inside || enclosing)
        });
        if !conflicts {
            accepted.push((h, t));
        }
    }

    fn build_range(
        lo: i32,
        hi: i32,
        loops: &[(i32, i32)],
        skip_header: Option<i32>,
    ) -> Vec<RegionItem> {
        let mut items = Vec::new();
        let mut cur = lo;
        while cur <= hi {
            if skip_header != Some(cur) {
                if let Some(&(_, end)) = loops.iter().find(|&&(h, t)| h == cur && t <= hi) {
                    let children = if cur == end {
                        vec![RegionItem::Seg(cur)]
                    } else {
                        build_range(cur, end, loops, Some(cur))
                    };
                    items.push(RegionItem::Loop {
                        header: cur,
                        end,
                        children,
                    });
                    cur = end + 1;
                    continue;
                }
            }
            items.push(RegionItem::Seg(cur));
            cur += 1;
        }
        items
    }

    build_range(0, n - 1, &accepted, None)
}

/// Emit the cold `if (NEXT != 0)` dispatcher for one region `items` covering
/// contiguous segment IDs `base..=last`. On the hot path (`NEXT == 0`), this
/// executes a single not-taken branch and falls straight into `items[0]`.
/// On resume / outer dispatch (`NEXT != 0`), it clears `NEXT = 0` on leaf or
/// child-header landings and preserves `NEXT` strictly when routing into a
/// multi-segment child loop's interior.
///
/// Small regions (`items.len() <= 6`) lower to direct `cmp + br_if` checks
/// (zero indirect `br xN` jump tables); larger regions use at most one `br_table`.
pub(super) fn emit_region_dispatcher(
    out: &mut Seq,
    items: &[RegionItem],
    label_stack: &[Label],
) {
    debug_assert!(!items.is_empty());
    let base = items[0].entry_id();
    let last = items.last().unwrap().end_id();
    let span = (last - base + 1) as usize;
    let exit_depth = label_stack
        .iter()
        .rev()
        .position(|l| *l == Label::Exit)
        .expect("Exit label must be open") as u32;

    out.extend(local_get(NEXT));
    out.extend([Op::IF, 0x40]); // depth +1

    if items.len() <= 6 {
        // Direct comparisons: zero jump table, zero ARM64 `br xN`.
        out.extend(local_get(NEXT));
        out.extend(local_set(T1));
        for (c, item) in items.iter().enumerate() {
            let h = item.entry_id();
            let t = item.end_id();
            if item.is_multi_seg_loop() {
                // Interior target `h + 1 ..= t`: keep `NEXT = T1` and enter loop.
                out.extend(local_get(T1));
                out.extend(i32c(h + 1));
                out.push(Op::I32_SUB);
                out.extend(i32c(t - h));
                out.push(Op::I32_LT_U);
                out.push(Op::BR_IF);
                out.extend(uleb(c as u32 + 1));
            }
        }
        // Target is either a leaf, a child loop header, or out of range: clear `NEXT = 0`.
        out.extend(i32c(0));
        out.extend(local_set(NEXT));
        for (c, item) in items.iter().enumerate() {
            let h = item.entry_id();
            out.extend(local_get(T1));
            out.extend(i32c(h));
            out.push(Op::I32_EQ);
            out.push(Op::BR_IF);
            out.extend(uleb(c as u32 + 1));
        }
        // Invalid `NEXT` exits the function cleanly.
        out.push(Op::BR);
        out.extend(uleb(exit_depth + 1));
        out.push(Op::END);
        return;
    }

    let mut target_child: Vec<u32> = Vec::with_capacity(span);
    let mut target_interior: Vec<bool> = Vec::with_capacity(span);
    let mut multi_loops: Vec<(usize, i32, i32)> = Vec::new();
    for (c, item) in items.iter().enumerate() {
        if item.is_multi_seg_loop() {
            multi_loops.push((c, item.entry_id(), item.end_id()));
        }
    }
    for off in 0..span {
        let seg_id = base + off as i32;
        let child_idx = items
            .iter()
            .position(|it| seg_id >= it.entry_id() && seg_id <= it.end_id())
            .expect("region items must cover contiguous range");
        let interior = items[child_idx].is_multi_seg_loop() && seg_id > items[child_idx].entry_id();
        target_child.push(child_idx as u32);
        target_interior.push(interior);
    }

    if multi_loops.len() <= 4 {
        // Check the <= 4 multi-segment child loops directly (keeping NEXT intact),
        // then clear NEXT = 0 and use ONE single `br_table`.
        out.extend(local_get(NEXT));
        out.extend(local_set(T1));
        for &(c, h, t) in &multi_loops {
            out.extend(local_get(T1));
            out.extend(i32c(h + 1));
            out.push(Op::I32_SUB);
            out.extend(i32c(t - h));
            out.push(Op::I32_LT_U);
            out.push(Op::BR_IF);
            out.extend(uleb(c as u32 + 1));
        }
        out.extend(i32c(0));
        out.extend(local_set(NEXT));
        out.extend(local_get(T1));
        if base != 0 {
            out.extend(i32c(base));
            out.push(Op::I32_SUB);
        }
        out.push(Op::BR_TABLE);
        out.extend(uleb(span as u32));
        for &c in &target_child {
            out.extend(uleb(c + 1));
        }
        out.extend(uleb(exit_depth + 1));
    } else {
        out.extend([Op::BLOCK, 0x40]); // $keep_next: depth +2
        out.extend(local_get(NEXT));
        out.extend(local_set(T1));
        out.extend(i32c(0));
        out.extend(local_set(NEXT));
        out.extend(local_get(T1));
        if base != 0 {
            out.extend(i32c(base));
            out.push(Op::I32_SUB);
        }
        out.push(Op::BR_TABLE);
        out.extend(uleb(span as u32));
        for off in 0..span {
            if target_interior[off] {
                out.extend(uleb(0)); // break to $keep_next
            } else {
                out.extend(uleb(target_child[off] + 2));
            }
        }
        out.extend(uleb(exit_depth + 2));
        out.push(Op::END); // end $keep_next: back to depth +1
        out.extend(local_get(T1));
        out.extend(local_set(NEXT));
        out.extend(local_get(T1));
        if base != 0 {
            out.extend(i32c(base));
            out.push(Op::I32_SUB);
        }
        out.push(Op::BR_TABLE);
        out.extend(uleb(span as u32));
        for &c in &target_child {
            out.extend(uleb(c + 1));
        }
        out.extend(uleb(exit_depth + 1));
    }
    out.push(Op::END); // end if
}

/// Control-flow emitter backed by an explicit open-label stack, lowering both
/// forward edges and structured natural-loop backedges to direct Wasm `br`/`br_if`.
pub(super) struct StructuredFlow<'a> {
    label_stack: &'a [Label],
}

impl<'a> StructuredFlow<'a> {
    pub(super) fn new(label_stack: &'a [Label]) -> Self {
        Self { label_stack }
    }

    pub(super) fn top_depth(&self) -> u32 {
        self.label_stack
            .iter()
            .rev()
            .position(|l| *l == Label::Top)
            .expect("Top label must be open") as u32
    }

    fn direct_depth(&self, target: i32) -> Option<u32> {
        self.label_stack
            .iter()
            .rev()
            .position(|l| {
                matches!(l, Label::Seg(entry, _) if *entry == target)
                    || *l == Label::LoopHeader(target)
            })
            .map(|d| d as u32)
    }

    fn forward_loop_entry_depth(&self, target: i32) -> Option<u32> {
        self.label_stack
            .iter()
            .rev()
            .position(|l| matches!(l, Label::Seg(entry, end) if target > *entry && target <= *end))
            .map(|d| d as u32)
    }

    fn is_implicit_fallthrough(&self, target: i32) -> bool {
        matches!(self.label_stack.last(), Some(Label::Seg(entry, _)) if *entry == target)
    }

    fn branch(&self, target: i32, nesting: u32) -> Seq {
        let mut code = Vec::new();
        let depth = match self.direct_depth(target) {
            Some(depth) => depth,
            None => {
                code.extend(i32c(target));
                code.extend(local_set(NEXT));
                self.forward_loop_entry_depth(target)
                    .unwrap_or_else(|| self.top_depth())
            }
        };
        code.push(Op::BR);
        code.extend(uleb(depth + nesting));
        code
    }

    pub(super) fn transfer(&self, target: i32) -> Seq {
        if self.is_implicit_fallthrough(target) {
            Vec::new()
        } else {
            self.branch(target, 0)
        }
    }

    pub(super) fn conditional(&self, condition: Seq, target: i32, successor: i32) -> Seq {
        let mut code = condition;
        if let Some(depth) = self.direct_depth(target) {
            code.push(Op::BR_IF);
            code.extend(uleb(depth));
        } else {
            code.extend([Op::IF, 0x40]);
            code.extend(self.branch(target, 1));
            code.push(Op::END);
        }
        code.extend(self.transfer(successor));
        code
    }

    pub(super) fn fused_jcc(
        &self,
        setup: Seq,
        condition: Seq,
        jcc: &Insn,
        context: &EmitCtx,
        successor: i32,
    ) -> (Seq, u32) {
        let target = jcc
            .rel
            .and_then(|address| context.id.get(&address).copied())
            .unwrap_or(successor);
        let mut code = setup;
        let jcc_off = code.len() as u32;
        code.extend(self.conditional(condition, target, successor));
        (code, jcc_off)
    }

    pub(super) fn instruction(
        &self,
        insn: &Insn,
        context: &EmitCtx,
        successor: i32,
    ) -> Option<Seq> {
        match insn.mnem {
            Mnem::Jmp => insn
                .rel
                .and_then(|address| context.id.get(&address))
                .map(|&target| self.transfer(target)),
            Mnem::Jcc | Mnem::Jcxz => {
                let condition = if insn.mnem == Mnem::Jcxz {
                    let mut code = reg(abi::ECX);
                    code.push(Op::I32_EQZ);
                    code
                } else {
                    emit_cond(insn.cc.unwrap_or(0))
                };
                let target = insn
                    .rel
                    .and_then(|address| context.id.get(&address).copied())
                    .unwrap_or(successor);
                Some(self.conditional(condition, target, successor))
            }
            _ => None,
        }
    }
}

pub(super) struct ForwardFlow {
    current: i32,
    count: i32,
}

impl ForwardFlow {
    pub(super) fn new(current: usize, count: usize) -> Self {
        debug_assert!(current < count);
        Self {
            current: current as i32,
            count: count as i32,
        }
    }

    pub(super) fn loop_depth(&self) -> u32 {
        (self.count - self.current - 1) as u32
    }

    fn forward_depth(&self, target: i32) -> Option<u32> {
        (target > self.current && target < self.count).then(|| (target - self.current - 1) as u32)
    }

    fn branch(&self, target: i32, nesting: u32) -> Seq {
        let mut code = Vec::new();
        let depth = match self.forward_depth(target) {
            Some(depth) => depth,
            None => {
                code.extend(i32c(target));
                code.extend(local_set(NEXT));
                self.loop_depth()
            }
        };
        code.push(Op::BR);
        code.extend(uleb(depth + nesting));
        code
    }

    pub(super) fn transfer(&self, target: i32) -> Seq {
        if self.forward_depth(target) == Some(0) {
            // The next END closes the destination's entry label.
            Vec::new()
        } else {
            self.branch(target, 0)
        }
    }

    fn conditional(&self, condition: Seq, target: i32, successor: i32) -> Seq {
        let mut code = condition;
        if let Some(depth) = self.forward_depth(target) {
            code.push(Op::BR_IF);
            code.extend(uleb(depth));
        } else {
            code.extend([Op::IF, 0x40]);
            code.extend(self.branch(target, 1));
            code.push(Op::END);
        }
        code.extend(self.transfer(successor));
        code
    }

    /// Leave calls, returns, external transfers and indirect switches with the
    /// existing emitter, which receives loop_depth() for its dispatch branches.
    pub(super) fn instruction(
        &self,
        insn: &Insn,
        context: &EmitCtx,
        successor: i32,
    ) -> Option<Seq> {
        match insn.mnem {
            Mnem::Jmp => insn
                .rel
                .and_then(|address| context.id.get(&address))
                .map(|&target| self.transfer(target)),
            Mnem::Jcc | Mnem::Jcxz => {
                let condition = if insn.mnem == Mnem::Jcxz {
                    let mut code = reg(abi::ECX);
                    code.push(Op::I32_EQZ);
                    code
                } else {
                    emit_cond(insn.cc.unwrap_or(0))
                };
                // Match emit_insn's existing unresolved-conditional semantics.
                let target = insn
                    .rel
                    .and_then(|address| context.id.get(&address).copied())
                    .unwrap_or(successor);
                Some(self.conditional(condition, target, successor))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/translate/program/flow.rs"]
mod tests;
