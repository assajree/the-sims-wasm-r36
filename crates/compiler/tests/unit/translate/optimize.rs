use super::*;
use crate::translate::{emit_helpers::i32c, test_support::execute_sequences_v8};
use crate::wasm::opcodes::Op;

#[path = "optimize/flags.rs"]
mod flags;

#[test]
fn promotion_publishes_state_at_calls_control_edges_memory_and_arithmetic_faults() {
    let mut code = Vec::new();
    for _ in 0..3 {
        code.extend(reg(0));
        code.extend(i32c(17));
        code.push(Op::I32_ADD);
        code.extend([Op::GLOBAL_SET, 0]);
    }
    code.extend([Op::CALL, 0]);
    code.extend(reg(0));
    code.extend([Op::IF, 0x40]);
    code.extend(set_reg(1, reg(0)));
    code.extend([Op::ELSE]);
    code.extend(set_reg(1, i32c(99)));
    code.push(Op::END);
    code.extend(i32c(100));
    code.extend(reg(1));
    code.extend([Op::I32_STORE, 2, 0]);
    for _ in 0..3 {
        code.extend(set_reg(2, reg(1)));
    }
    code.extend(reg(2));
    code.extend(i32c(0));
    code.push(0x6d); // i32.div_s traps
    code.push(0x1a);
    let (optimized, offsets) = promote(&code);
    assert!(offsets.windows(2).all(|pair| pair[0].0 < pair[1].0));
    execute_sequences_v8(
        &[("plain", code), ("optimized", optimized)],
        r#"
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
const wasm=readFileSync(0), names=['eax','ecx','edx','ebx','esp','ebp','esi','edi','flags','fp_top','fp_status','trap_va','call_target','resume_next','actual_return','teb_base'];
for (const value of [-51,0,1,0x7fffffff,-2147483648]) {
 const outcomes=[];
 for(const routine of ['plain','optimized']) {
  const env={memory:new WebAssembly.Memory({initial:1})};
  for(const [i,name] of names.entries())env[name]=new WebAssembly.Global({value:'i32',mutable:true},i);
  const observations=[];
  env.observe=()=>observations.push(names.map(name=>env[name].value));
  const {exports}=new WebAssembly.Instance(new WebAssembly.Module(wasm),{env});
  env.eax.value=value;
  assert.throws(()=>exports[routine](),WebAssembly.RuntimeError);
  outcomes.push({observations,registers:names.map(name=>env[name].value),memory:[...new Uint8Array(env.memory.buffer,100,4)]});
 }
 assert.deepEqual(outcomes[1],outcomes[0]);
}

"#,
    );
}

#[test]
fn promotion_keeps_clean_registers_across_memory_and_publishes_each_fault_boundary() {
    let mut code = Vec::new();
    for offset in [0, 4, 8, 12] {
        code.extend(set_reg(0, {
            let mut value = reg(0);
            value.extend(i32c(17));
            value.push(Op::I32_ADD);
            value
        }));
        code.extend(reg(5));
        code.extend(i32c(offset));
        code.push(Op::I32_ADD);
        code.extend([Op::I32_LOAD, 2, 0]);
        code.extend([Op::GLOBAL_SET, 1]);
        code.extend(reg(6));
        code.extend(i32c(offset));
        code.push(Op::I32_ADD);
        code.extend(reg(1));
        code.extend([Op::I32_STORE, 2, 0]);
    }
    code.extend([Op::CALL, 0]);
    // The observer changes registers and grows/replaces the memory buffer.
    // No cached value may survive that call, even for read-only registers.
    for _ in 0..3 {
        code.extend(set_reg(0, reg(5)));
        code.extend(set_reg(1, reg(6)));
    }
    code.extend(reg(5));
    code.extend([Op::I32_LOAD, 2, 0, Op::GLOBAL_SET, 2]);
    let (optimized, _) = promote(&code);
    execute_sequences_v8(
        &[("plain", code), ("optimized", optimized)],
        r#"
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
const module=new WebAssembly.Module(readFileSync(0));
const names=['eax','ecx','edx','ebx','esp','ebp','esi','edi','flags','fp_top','fp_status','trap_va','call_target','resume_next','actual_return','teb_base'];
let cases=0;
for(const source of [64,0,65520,65524,65528,65532,65533,65536,0xfffffff8]) {
 for(const destination of [128,64,65,65520,65524,65528,65532,65535,65536,0xfffffffc]) {
  for(const stop of [false,true]) {
   const results=[];
   for(const routine of ['plain','optimized']) {
    const observations=[];
    const env={memory:new WebAssembly.Memory({initial:1,maximum:2}),observe(){
     observations.push(names.map(n=>env[n].value));
     if(stop)throw new Error('observer stop');
     env.memory.grow(1);env.ebp.value=65536;env.esi.value=65540;
     new DataView(env.memory.buffer).setUint32(65536,0xaabbccdd,true);
    }};
    for(const [i,name] of names.entries())env[name]=new WebAssembly.Global({value:'i32',mutable:true},i*317);
    new Uint8Array(env.memory.buffer).fill(0xa5);
    env.ebp.value=source;env.esi.value=destination;
    const {exports}=new WebAssembly.Instance(module,{env});
    let error;
    try{exports[routine]()}catch(e){error=e instanceof WebAssembly.RuntimeError?'memory fault':e.message}
    results.push({registers:names.map(n=>env[n].value),memory:new Uint8Array(env.memory.buffer).slice(),observations,error});
   }
   assert.deepEqual(results[1],results[0],JSON.stringify({source,destination,stop}));cases++;
  }
 }
}
assert.equal(cases,180);
"#,
    );
}

fn parse_ops(code: &[u8]) -> Vec<Operator<'_>> {
    let mut reader = OperatorsReader::new(BinaryReader::new(code, 0));
    let mut ops = Vec::new();
    while !reader.eof() {
        ops.push(reader.read().expect("valid wasm operator"));
    }
    ops
}

#[test]
fn native_function_wide_promotes_across_loop_and_block_trace_without_bloat() {
    let mut code = Vec::new();
    // block $exit { loop $top {
    //   call 0 (blockTrace);
    //   eax = eax + [ecx];
    //   ecx = ecx + 4;
    //   if (eax != 0) { eax = eax + 1; } else { eax = eax + 2; }
    //   br_if $top (ecx != 0);
    // } }
    code.extend([Op::BLOCK, 0x40, Op::LOOP, 0x40]);
    code.extend([Op::CALL, 0]);
    code.extend(reg(0));
    code.extend(reg(1));
    code.extend([Op::I32_LOAD, 2, 0]);
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.extend(reg(1));
    code.extend(i32c(4));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 1]);
    code.extend(reg(0));
    code.extend([Op::IF, 0x40]);
    code.extend(reg(0));
    code.extend(i32c(1));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.push(Op::ELSE);
    code.extend(reg(0));
    code.extend(i32c(2));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.push(Op::END);
    code.extend(reg(1));
    code.extend([Op::BR_IF, 0]);
    code.extend([Op::END, Op::END]);

    let orig_globals = parse_ops(&code)
        .iter()
        .filter(|op| matches!(op, Operator::GlobalGet { .. } | Operator::GlobalSet { .. }))
        .count();

    let (opt, offsets) = promote_native_function(&code, Some(0), true, true);
    assert_eq!(offsets.first().copied(), Some((0, 0)));
    assert_eq!(offsets.last().copied(), Some((code.len() as u32, opt.len() as u32)));
    assert!(offsets.windows(2).all(|p| p[0].0 < p[1].0 && p[0].1 <= p[1].1));

    let ops = parse_ops(&opt);
    let opt_globals = ops
        .iter()
        .filter(|op| matches!(op, Operator::GlobalGet { .. } | Operator::GlobalSet { .. }))
        .count();
    assert!(
        opt_globals < orig_globals,
        "expected fewer global ops ({opt_globals} < {orig_globals})"
    );

    // Zero global ops for eax (0) or ecx (1) inside the loop body!
    let loop_start = ops
        .iter()
        .position(|op| matches!(op, Operator::Loop { .. }))
        .unwrap();
    let loop_end = ops.len() - 2; // before final END, END, and exit publish
    let mut depth = 0i32;
    for op in &ops[loop_start..loop_end] {
        match op {
            Operator::Block { .. } | Operator::Loop { .. } | Operator::If { .. } => depth += 1,
            Operator::End => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Operator::GlobalGet { global_index } | Operator::GlobalSet { global_index }
                if *global_index <= 1 =>
            {
                panic!("unexpected global op {op:?} inside loop body");
            }
            _ => {}
        }
    }
}

#[test]
fn native_function_wide_publishes_and_reloads_around_real_calls_returns_and_traps() {
    let mut code = Vec::new();
    // Seg 0: write eax (0), read ebp (5)
    code.extend(set_reg(0, reg(5)));
    code.extend([Op::BLOCK, 0x40]);
    // Seg 1: read/write eax, read ebp, early return
    code.extend(reg(0));
    code.extend(reg(5));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.extend(reg(0));
    code.extend([Op::IF, 0x40, Op::RETURN, Op::END]);
    // Real call (fn 1 != blockTrace fn 0)
    code.extend([Op::CALL, 1]);
    // Seg 2: read/write eax, read ebp, trapping div
    code.extend(reg(0));
    code.extend(reg(5));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.extend(reg(0));
    code.extend(reg(5));
    code.push(0x6d); // i32.div_s (trap)
    code.extend([Op::GLOBAL_SET, 0]);
    // Seg 3: another read/write eax, read ebp so both are profitable across segments
    code.extend([Op::IF, 0x40]);
    code.extend(reg(0));
    code.extend(reg(5));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.push(Op::END);
    code.extend([Op::IF, 0x40]);
    code.extend(reg(0));
    code.extend(reg(5));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.push(Op::END);
    code.push(Op::END);

    let (opt, offsets) = promote_native_function(&code, Some(0), true, false);
    assert!(offsets.windows(2).all(|p| p[0].0 < p[1].0));
    let ops = parse_ops(&opt);

    // Read-only ebp (5) must NEVER be written back via GlobalSet 5.
    assert!(
        !ops.iter()
            .any(|op| matches!(op, Operator::GlobalSet { global_index: 5 })),
        "read-only register 5 should never be published"
    );

    // Around Call 1: GlobalSet 0 before, GlobalGet 0 & GlobalGet 5 after.
    let call_pos = ops
        .iter()
        .position(|op| matches!(op, Operator::Call { function_index: 1 }))
        .unwrap();
    assert!(
        ops[..call_pos]
            .iter()
            .rev()
            .take(4)
            .any(|op| matches!(op, Operator::GlobalSet { global_index: 0 })),
        "written register 0 must be published before real call"
    );
    assert!(
        ops[call_pos + 1..]
            .iter()
            .take(6)
            .any(|op| matches!(op, Operator::GlobalGet { global_index: 0 })),
        "promoted register 0 must be reloaded after real call"
    );
    assert!(
        ops[call_pos + 1..]
            .iter()
            .take(6)
            .any(|op| matches!(op, Operator::GlobalGet { global_index: 5 })),
        "read-only promoted register 5 must be reloaded after real call"
    );

    // Before Return and before i32.div_s: GlobalSet 0 must be emitted.
    let ret_pos = ops
        .iter()
        .position(|op| matches!(op, Operator::Return))
        .unwrap();
    assert!(ops[..ret_pos]
        .iter()
        .rev()
        .take(4)
        .any(|op| matches!(op, Operator::GlobalSet { global_index: 0 })));

    let div_pos = ops
        .iter()
        .position(|op| matches!(op, Operator::I32DivS))
        .unwrap();
    assert!(ops[..div_pos]
        .iter()
        .rev()
        .take(4)
        .any(|op| matches!(op, Operator::GlobalSet { global_index: 0 })));
}

#[test]
fn native_function_wide_respects_code_size_guard_and_implicit_exit_bailout() {
    // Call-heavy function with only 2 uses of eax -> must NOT bloat with 12 sync ops.
    let mut call_heavy = Vec::new();
    call_heavy.extend(set_reg(0, i32c(1)));
    for _ in 0..5 {
        call_heavy.extend([Op::CALL, 1]);
    }
    call_heavy.extend(set_reg(0, i32c(2)));
    let (opt_heavy, _) = promote_native(&call_heavy);
    let heavy_globals = parse_ops(&opt_heavy)
        .iter()
        .filter(|op| matches!(op, Operator::GlobalGet { .. } | Operator::GlobalSet { .. }))
        .count();
    assert_eq!(heavy_globals, 2, "call-heavy function must not over-promote");

    // allow_func_wide = false must skip function-wide entry loads.
    let mut multi_seg = Vec::new();
    multi_seg.extend([Op::BLOCK, 0x40, Op::LOOP, 0x40]);
    for _ in 0..3 {
        multi_seg.extend(set_reg(0, reg(0)));
        multi_seg.extend([Op::IF, 0x40, Op::END]);
    }
    multi_seg.extend([Op::END, Op::END]);
    let (opt_disabled, _) = promote_native_function(&multi_seg, None, false, true);
    assert!(matches!(
        parse_ops(&opt_disabled).first(),
        Some(Operator::Block { .. })
    ));

    // Branch targeting implicit function body (br 0 at depth 0) must bail out
    // cleanly to straight-line promotion (byte-for-byte identical to promote_inner).
    let mut implicit_br = Vec::new();
    for _ in 0..4 {
        implicit_br.extend(set_reg(0, reg(0)));
        implicit_br.extend([Op::IF, 0x40, Op::END]);
    }
    implicit_br.extend([Op::BR, 0]);
    let (opt_br, offsets_br) = promote_native_function(&implicit_br, None, true, true);
    let (expected_br, _) = promote_inner(&implicit_br, false, &[false; REGISTERS]);
    assert_eq!(
        offsets_br.last().copied(),
        Some((implicit_br.len() as u32, opt_br.len() as u32))
    );
    assert_eq!(
        opt_br, expected_br,
        "implicit function-body branch must bail out to straight-line promotion"
    );
}

#[test]
fn native_function_wide_hoists_single_segment_zero_call_loop_without_bloat() {
    // Tight 1-segment loop body touching eax (0) and ecx (1) only inside the loop.
    let mut code = Vec::new();
    code.extend([Op::BLOCK, 0x40, Op::LOOP, 0x40]);
    code.extend(reg(0));
    code.extend(reg(1));
    code.push(Op::I32_ADD);
    code.extend([Op::GLOBAL_SET, 0]);
    code.extend(reg(1));
    code.extend(i32c(1));
    code.push(Op::I32_SUB);
    code.extend([Op::GLOBAL_SET, 1]);
    code.extend(reg(1));
    code.extend([Op::BR_IF, 0]);
    code.extend([Op::END, Op::END]);

    // With has_loops = true, both eax and ecx are hoisted out of the loop at 0 code-size cost.
    let (opt_loop, _) = promote_native_function(&code, None, true, true);
    let ops = parse_ops(&opt_loop);
    let loop_start = ops
        .iter()
        .position(|op| matches!(op, Operator::Loop { .. }))
        .unwrap();
    let mut depth = 0i32;
    for op in &ops[loop_start..] {
        match op {
            Operator::Block { .. } | Operator::Loop { .. } | Operator::If { .. } => depth += 1,
            Operator::End => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Operator::GlobalGet { global_index } | Operator::GlobalSet { global_index }
                if *global_index <= 1 =>
            {
                panic!("single-segment loop register {global_index} was not hoisted out of loop");
            }
            _ => {}
        }
    }

    // With has_loops = false (acyclic), 1-segment registers must NOT be hoisted to function entry.
    let (opt_acyclic, _) = promote_native_function(&code, None, true, false);
    assert!(
        matches!(parse_ops(&opt_acyclic).first(), Some(Operator::Block { .. })),
        "acyclic single-segment registers must stay inside their segment"
    );
}
