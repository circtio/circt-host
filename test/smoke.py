"""Exercise the pinned tool, the typed reader and the separate pass process."""
import io
import struct
import subprocess
import sys
from pathlib import Path

opt, reader, importer = sys.argv[1:]
register = b"""
hw.module @Register(in %clock: !seq.clock, in %d: i8, out q: i8) {
  %r = seq.compreg %d, %clock : i8 loc("dff"("register.sv":12:6))
  hw.output %r : i8
}
hw.module @Unused(in %x: i1, out y: i1) { hw.output %x : i1 }
"""
choice = b"""
func.func @choose(%pred: i1, %a: i8, %b: i8) -> i8 {
  %r = scf.if %pred -> (i8) {
    scf.yield %a : i8
  } else {
    scf.yield %b : i8
  }
  return %r : i8
}
"""


def run(data, *args):
    return subprocess.run(args, input=data, stdout=subprocess.PIPE, check=True).stdout


def compile_mlir(source):
    return run(source, opt, "--mlir-disable-threading", "--emit-bytecode")


def expect(actual, expected):
    if actual != expected:
        raise AssertionError(f"expected {expected!r}, got {actual!r}")


def check_view(data):
    # Decode only the RHDL-CAPI-5 records used by this hardware fixture.
    stream = io.BytesIO(data)

    def uint():
        return struct.unpack("<I", stream.read(4))[0]

    def text():
        return stream.read(uint()).decode()

    def items(item):
        return [item() for _ in range(uint())]

    def attribute():
        key, tag = text(), uint()
        decode = (text, lambda: items(text), lambda: items(uint),
                  lambda: items(lambda: (text(), uint(), text())))
        return key, decode[tag]()

    def operation():
        name, _location = text(), text()
        spans = items(lambda: (text(), text(), uint(), uint(), uint(), uint()))
        items(attribute)
        operands = items(uint)
        results = items(lambda: (uint(), text(), uint(), uint(), uint(), uint()))
        expect(uint(), 0)  # regions
        return name, spans, operands, results

    expect(text(), "RHDL-CAPI-5")
    expect(uint(), 1)
    expect(text(), "hw.module")
    text()  # location
    expect(dict(items(attribute))["sym_name"], "Register")
    expect(items(lambda: (text(), text(), uint())),
           [("clock", "!seq.clock", 1), ("d", "i8", 8)])
    expect(items(lambda: (text(), text(), uint())), [("q", "i8", 8)])
    items(lambda: items(lambda: (text(), text(), uint(), uint(), uint(), uint())))  # output sites
    reg, output = items(operation)
    expect(reg[0], "seq.compreg")
    expect(reg[1][0][:4], ("register.sv", "dff", 12, 6))
    expect(reg[2:], ([1, 0], [(2, "i8", 8, 0, 0, 0)]))
    expect(output[0], "hw.output")
    expect(output[2:], ([2], []))
    expect(stream.read(1), b"")


projected = run(compile_mlir(register), reader, "project", "Register")
check_view(run(compile_mlir(projected), reader, "inspect"))
program = compile_mlir(choice)
unsupported = subprocess.run([reader, "lower-scf"], input=program, stderr=subprocess.PIPE)
expect(unsupported.returncode, 1)
expect(unsupported.stderr.strip(), b"Unknown CIRCT host operation")
lowered = run(program, importer, "lower-scf")
expect(lowered[:4], b"ML\xefR")
assembly = run(lowered, opt)
if b"cf.cond_br" not in assembly or b"scf.if" in assembly:
    raise AssertionError(f"SCF conversion failed: {assembly!r}")

# Restore properties that ordinary FIRRTL lowering cannot express. Start with
# bytecode to ensure this works independently of the assembly printer's format.
annotated = b"""
hw.module @Register(in %clk: !seq.clock, in %d: i8, out q: i8)
    attributes {sv.attributes = [#sv.attribute<"circt_rb_param_v1_5_8_WIDTH">,
                                #sv.attribute<"circt_rb_param_v1_s4_9_OFFSET">]} {
  %r = seq.firreg %d clock %clk {sv.attributes = [#sv.attribute<"keep">,
      #sv.attribute<"circt_rb_preset_v1_8_a5">]} : i8
  hw.output %r : i8
}
hw.module @Top(in %clk: !seq.clock, in %d: i8, out q: i8) {
  %q = hw.instance "capture" @Register(clk: %clk: !seq.clock, d: %d: i8) -> (q: i8)
  hw.output %q : i8
}
"""
restored = run(compile_mlir(annotated), reader, "firrtl-attributes")
assembly = run(compile_mlir(restored), opt)
expect(b'circt_rb_' in assembly, False)
expect(b'#sv.attribute<"keep">' in assembly, True)
expect(b'preset 165' in assembly, True)
expect(assembly.count(b'WIDTH: i5 = 8'), 2)
expect(assembly.count(b'OFFSET: si4 = -7'), 2)
for bad_value in (b"7_1", b"8_1a5", b"8_x", b"8_"):
    bad = annotated.replace(b"8_a5", bad_value)
    failure = subprocess.run([reader, "firrtl-attributes"], input=bad, capture_output=True)
    expect(failure.returncode, 1)
    expect(b"preset" in failure.stderr, True)

# Keep element order and high bits even when packed words straddle limbs.
rom = b"""
hw.module @Lookup(in %address: i1, out data: i65) {
  %c = hw.aggregate_constant [1 : i65, -1 : i65] : !hw.array<2xi65>
  %table = hw.wire %c {sv.attributes = [#sv.attribute<"circt_rb_rom_v1_table">]} : !hw.array<2xi65>
  %r = hw.array_get %table[%address] : !hw.array<2xi65>, i1
  hw.output %r : i65
}
"""
packed = run(compile_mlir(rom), reader, "firrtl-attributes")
expect(b"hw.aggregate_constant" in packed, False)
expect(b'hw.constant 73786976294838206463 : i130' in packed, True)
expect(b'rhdl.memory = "table"' in run(compile_mlir(packed), opt), True)
tagged_rom = rom.replace(
    b'[#sv.attribute<"circt_rb_rom_v1_table">]', b'[#sv.attribute<"keep">, #sv.attribute<"circt_rb_rom_v1_table">]')
tagged = run(compile_mlir(tagged_rom), reader, "firrtl-attributes")
verified = run(compile_mlir(tagged), opt)
expect(b'#sv.attribute<"keep">' in verified, True)
expect(b'rhdl.memory = "table"' in verified, True)
expect(b'circt_rb_rom_v1_' in verified, False)

# An always-high clock has no rising edge. Only the event operand is
# inactive, the data use still reads one and a second clock still drives.
clocks = b"""
hw.module @ConstClock(in %d: i8, in %clk: !seq.clock, out high: i1, out init: i8, out live: i8) {
  %constant = seq.const_clock high
  %level = seq.from_clock %constant
  %r = seq.firreg %d clock %constant preset 33 : i8
  %live = seq.firreg %d clock %clk : i8
  hw.output %level, %r, %live : i1, i8, i8
}
"""
prepared = run(compile_mlir(clocks), reader, "arc-presets")
expect(b"seq.const_clock high" in prepared, True)
expect(b"seq.const_clock low" in prepared, True)
expect(b"clock %clk" in prepared, True)
expect(run(compile_mlir(prepared), reader, "arc-presets"), b"")

# FIRRTL also emits vector registers without a power-on value. Leave
# these unmodified, as there is no preset that needs packing.
array_register = b"""
hw.module @ArrayReg(in %d: !hw.array<4xi8>, in %clk: !seq.clock, out q: !hw.array<4xi8>) {
  %r = seq.firreg %d clock %clk : !hw.array<4xi8>
  hw.output %r : !hw.array<4xi8>
}
"""
expect(run(compile_mlir(array_register), reader, "arc-presets"), b"")
initialized = array_register.replace(b"clock %clk :", b"clock %clk preset 42 :")
packed = run(compile_mlir(initialized), reader, "arc-presets")
expect(b"preset 42 : i32" in run(compile_mlir(packed), opt), True)
# A Verilog preset must be a constant at time zero. CIRCT 1.162 puts
# packed assignment patterns on an intermediate net, which is not yet
# driven when the register is initialized. Preserve tied clocks here.
expect(run(compile_mlir(clocks), reader, "verilog-presets"), b"")
expect(run(compile_mlir(array_register), reader, "verilog-presets"), b"")
verilog = run(compile_mlir(initialized), reader, "verilog-presets")
expect(run(compile_mlir(verilog), opt), run(compile_mlir(packed), opt))
expect(run(compile_mlir(verilog), reader, "verilog-presets"), b"")

# Source dialects are inspected before canonicalization erases conditional
# connections and memory ports. The compact view deliberately omits the DAG.

tools = Path(opt).parent
fir = b"""
FIRRTL version 5.1.0
circuit Table :
  public module Table :
    input clk : Clock
    input idx : UInt<2>
    output y : SInt<12>
    cmem words : SInt<12>[4]
    read mport r = words[idx], clk
    connect y, r @[Table.scala 11:6]
"""
source = run(fir, tools / "firtool", "--format=fir", "--parse-only", "--mlir-print-debuginfo")
full = run(source, reader, "inspect-source")
expect(b"CIRCT-SOURCE-1" in full, True)
expect(b"chirrtl.combmem" in full, True)
expect(b"Table.scala" in full, True)
compact = run(compile_mlir(source), reader, "inspect-source-modules")
expect(b"CIRCT-SOURCE-MODULES-1" in compact, True)
expect(b"firrtl.module" in compact, True)
expect(b"chirrtl.combmem" in compact, False)
expect(b"Table.scala" in compact, True)

sv = b"""
module Flop(input logic c, input logic [7:0] d, output logic [7:0] q);
  always_ff @(posedge c) q <= ~d;
endmodule
"""
source = run(sv, tools / "circt-verilog", "--format=sv", "--ir-moore", "--mlir-print-debuginfo", "-")
bytecode = compile_mlir(source)
full = run(bytecode, reader, "inspect-source")
compact = run(bytecode, reader, "inspect-source-modules")
for op in [b"moore.module", b"moore.procedure", b"moore.detect_event", b"moore.nonblocking_assign"]:
    expect(op in full and op in compact, True)
expect(b"moore.not" in full, True)
expect(b"moore.not" in compact, False)
