"""The Rust host accepts the existing command streams and preserves FIRRTL debug info.

Run with Python 3, the path to circt-opt and the workers' directory. An optional
third argument checks all legacy commands against an independent reference build.
"""
from pathlib import Path
import subprocess
import sys

tools = Path(sys.argv[1]).resolve().parent
workers = Path(sys.argv[2])
baseline = Path(sys.argv[3]) if len(sys.argv) > 3 else None
magic = b'ML\xefR'
seen = set()


def run(data, *args):
    return subprocess.run(args, input=data, stdout=subprocess.PIPE, check=True).stdout


for worker in ('circt-host', 'circt-host-import', 'circt-worker'):
    assert run(b'', workers / worker, '--circtio-protocol') == f'{worker} 2\n'.encode()


def command(data, name, *args, fail=None):
    if fail is None:
        seen.add(name)
    exe = {
        'materialize-initializers': 'circt-host-import',
        'lower-scf': 'circt-host-import',
        'lower-firrtl': 'circt-worker',
        'quote-firrtl': 'circt-worker',
    }.get(name, 'circt-host')
    argv = [workers / exe, name, *args]
    res = subprocess.run(argv, input=data, capture_output=True)
    if fail is not None:
        if res.returncode != 1 or fail not in res.stderr or res.stdout:
            raise AssertionError((argv, res.returncode, res.stderr, res.stdout[:128]))
        return
    if res.returncode != 0:
        raise AssertionError((argv, res.stderr))
    if baseline and exe != 'circt-worker' and name not in ('stub-modules', 'hw-summary', 'verilog-presets'):
        expect(run(data, baseline / exe, name, *args), res.stdout, name)
    return res.stdout


def expect(a, b, case):
    if a != b:
        raise AssertionError((case, a, b))


def require(part, data):
    if part not in data:
        raise AssertionError((part, data[:512]))


def projected(data):
    return run(data, tools / "circt-opt", "--strip-om", "--strip-emit", "--symbol-dce",
               "--mlir-print-debuginfo", "--mlir-disable-threading")


def parse(data):
    return run(data, tools / 'firtool', '--format=fir', '--parse-only',
               '--mlir-print-debuginfo', '--mlir-disable-threading', '--emit-bytecode')


# A named wire which would be dropped by FirtoolOptions' Release default.
counter = b"""FIRRTL version 5.1.0
circuit Counter:%[[{"class":"firrtl.AttributeAnnotation","target":"~Counter|Counter","description":"circt_rb_param_v1_4_8_WIDTH"},{"class":"firrtl.transforms.DontTouchAnnotation","target":"~Counter|Counter>r"},{"class":"firrtl.AttributeAnnotation","target":"~Counter|Counter>r","description":"circt_rb_preset_v1_8_2a"}]]
  public module Counter: @[example.rb 11:3]
    input clk: Clock
    input rst: AsyncReset
    input enable: UInt<1>
    output q: UInt<8>
    regreset r: UInt<8>, clk, rst, UInt<8>(0) @[example.rb 16:7]
    wire named: UInt<8>
    connect named, tail(add(r, UInt<1>(1)), 1) @[example.rb 18:11]
    when enable:
      connect r, named
    connect q, r
"""
memory = b"""FIRRTL version 5.1.0
circuit Mem:
  public module Mem:
    input clk: Clock
    input addr: UInt<2>
    input we: UInt<1>
    input d: UInt<8>
    output q: UInt<8>
    cmem words: UInt<8>[4]
    read mport r = words[addr], clk
    when we:
      write mport w = words[addr], clk
      connect w, d
    connect q, r
"""
for source in [counter, memory]:
    dialect = parse(source)
    result = command(dialect, 'lower-firrtl')
    expect(result[:4], magic, 'firrtl worker binary')
    direct = run(source, tools / 'firtool', '--format=fir', '--ir-hw', '--mlir-print-debuginfo',
                 '--mlir-disable-threading', '--no-dedup', '--preserve-values=named',
                 '--preserve-aggregate=1d-vec')
    hw = projected(result)
    expect(projected(direct), hw, 'FIRRTL lowering with locations')
    require(b'CIRCT-SOURCE-1', command(dialect, 'inspect-source'))
    require(b'CIRCT-SOURCE-MODULES-1', command(dialect, 'inspect-source-modules'))
    if source == counter:
        require(b'example.rb', hw)
        require(b'preset 42', command(hw, 'firrtl-attributes'))
        require(b'RHDL-CAPI-5', command(result, 'inspect'))
    require(b'hw.module', command(hw, 'project'))

# Scalar ports on private modules must not split each internal storage
# vector into separate registers carrying copies of the entire image.
storage = b"""FIRRTL version 7.0.0
circuit Use: %[[{"class":"firrtl.transforms.DontTouchAnnotation","target":"~Use|Leaf>words"},{"class":"firrtl.AttributeAnnotation","target":"~Use|Leaf>words","description":"circt_rb_preset_v1_10_41"}]]
  module Leaf:
    input clk: Clock
    input data: UInt<5>[2]
    output q: UInt<5>[2]
    reg words: UInt<5>[2], clk
    connect words, data
    connect q, words
  public module Use:
    input clk: Clock
    input data: UInt<5>[2]
    output q: UInt<5>[2]
    inst u of Leaf
    connect u.clk, clk
    connect u.data, data
    connect q, u.q
"""
hw = projected(command(parse(storage), 'lower-firrtl', '--scalar-ports'))
leaf_ports = next(line for line in hw.splitlines() if b'hw.module private @Leaf(' in line)
require(b'in %data_0 : i5', leaf_ports)
require(b'in %data_1 : i5', leaf_ports)
require(b'preset 65', command(hw, 'firrtl-attributes'))

# CIRCT 1.143 prints these field identifiers without MLIR quoting, even in
# bytecode type records. The compiler accepts generic assembly for this case.
fields = b"""FIRRTL version 5.1.0
circuit EscapedFields:
  public module EscapedFields:
    input bus: { `flip`: UInt<8>, flip `1st`: UInt<8>, `$ready`: UInt<1>, nested: { `a-b`: UInt<1> } }
    output ready: UInt<1>
    connect bus.`1st`, bus.`flip` @[fields-$file.rb 9:1]
    connect ready, xor(bus.`$ready`, bus.nested.`a-b`) @[fields-$file.rb 10:1]
"""
generic = run(fields, tools / 'firtool', '--format=fir', '--parse-only', '--mlir-print-op-generic',
              '--mlir-print-debuginfo', '--mlir-disable-threading')
direct = run(fields, tools / 'firtool', '--format=fir', '--ir-hw', '--mlir-print-debuginfo',
             '--mlir-disable-threading', '--no-dedup', '--preserve-values=named',
             '--preserve-aggregate=1d-vec')
quoted = command(generic, 'quote-firrtl')
require(b'"$ready":', quoted)
require(b'"a-b":', quoted)
require(b'fields-$file.rb', quoted)
run(quoted, tools / 'circt-opt', '--mlir-disable-threading')
expect(projected(command(generic, 'lower-firrtl')), projected(direct), 'escaped fields and source names')

# Both keywords and repeated underscores can change in the downstream
# Verilog and C++ printers. The ABI indexes inputs before outputs even
# when the original declaration interleaves them.
keywords = b"""hw.module @use(in %use : i3, out class : i3, in %i__a : i3) {
  hw.output %i__a : i3
}"""
mapped = run(keywords, workers / 'circt-host', 'verilator-ports', 'use', 'CirctioSimTop')
assert b'@CirctioSimTop(in %circtioP0 : i3, out circtioP2 : i3, in %circtioP1 : i3)' in mapped
assert b'hw.output %circtioP1 : i3' in mapped

hw = b"""hw.module @A(in %d : i8, out q : i8) {
  hw.output %d : i8
}"""
wrapper = b"""hw.module.extern @A(in %d : i8, out q : i8)
hw.module @Top(in %d : i8, out q : i8) {
  %q = hw.instance "a" @A(d: %d: i8) -> (q: i8)
  hw.output %q : i8
}
"""
for invalid in [[], ['link-wrapper'], ['link-wrapper', '0'], ['link-wrapper', str(len(hw))]]:
    result = subprocess.run([workers / 'circt-host', *invalid], input=hw, capture_output=True)
    expect((result.returncode, result.stdout), (2, b''), 'invalid invocation')
linked = command(hw + wrapper, 'link-wrapper', str(len(hw)))
require(b'hw.module @Top', linked)
taps = command(linked, 'tap-ports', 'Top', 'a/d', '4', 'a/q', '8')
require(b'arc.tap', taps)
require(b'comb.extract', taps)
command(linked, 'tap-ports', 'Top', 'a/d', '9', fail=b'incompatible port width')
command(linked, 'project', 'Top', fail=b'Invalid CIRCT projection')
require(b'hw.module @A', command(linked, 'export-modules'))
expect(b'', command(linked, 'arc-presets'), 'no-op presets')
expect(b'', command(linked, 'verilog-presets'), 'no-op Verilog presets')
require(b'hw.module @A', command(linked, 'lower-processes'))
require(b'hw.module @A', command(linked, 'resolve-signals'))
require(magic, command(linked, 'attach-presets'))
require(magic, command(linked, 'lower-scf'))
for op in [b'divu', b'modu', b'divs', b'mods']:
    divider = b"""hw.module @Div(in %a : i8, in %b : i8, out q : i8) {
      %q = comb.""" + op + b""" %a, %b : i8
      hw.output %q : i8
    }"""
    result = command(divider, 'synth-input')
    expect(result[:4], magic, 'divider lowering')
    lowered = run(result, tools / 'circt-opt')
    require(b'comb.mux', lowered)
    expect(b'comb.' + op in lowered, False, 'variable divider')
bus = b"""hw.module @Bus(in %a: i4, in %b: i4, out y: i4) {
  %time = llhd.constant_time <0ns, 0d, 1e>
  %zero = hw.constant 0 : i4
  %shared = llhd.sig %zero : <i4>
  llhd.drv %shared, %a after %time : i4
  llhd.drv %shared, %b after %time : i4
  %y = llhd.prb %shared : i4
  hw.output %y : i4
}
"""
command(bus, 'resolve-signals', fail=b'multiple drivers')
command(bus.replace(b'0ns', b'5ns'), 'resolve-signals', 'Bus.shared', fail=b'delayed driver')
require(b'comb.or %a, %b', command(bus, 'resolve-signals', 'Bus.shared'))

# This is the resultful form after llhd-hoist-signals. The dual-edge case
# samples a data input on *both* transitions, keeping two state elements.
# Since 1.162 a signal may have no initializer. Use the reference's element
# type, and never supply a zero where a design observes an undriven signal.
uninitialized = b"""hw.module @Wire(in %a: i8, out y: i8) {
  %time = llhd.constant_time <0ns, 0d, 1e>
  %wire = llhd.sig : <i8>
  llhd.drv %wire, %a after %time : i8
  %y = llhd.prb %wire : i8
  hw.output %y : i8
}
"""
require(b'hw.output %a', command(uninitialized, 'resolve-signals'))
command(uninitialized.replace(b'llhd.drv %wire, %a after %time : i8', b''),
        'resolve-signals', fail=b'undriven LLHD signal')

dual = b"""hw.module @Sample(in %clk: i1, in %d: i1, out q: i1) {
  %delay = llhd.constant_time <0ns, 0d, 1e>
  %true = hw.constant true
  %false = hw.constant false
  %q = llhd.sig %true {rhdl.initial = true} : <i1>
  %value:2 = llhd.process -> i1, i1 {
    cf.br ^idle(%false, %false : i1, i1)
  ^idle(%data: i1, %enable: i1):
    llhd.wait yield (%data, %enable : i1, i1), (%clk : i1), ^resume
  ^resume:
    cf.br ^idle(%d, %true : i1, i1)
  }
  llhd.drv %q, %value#0 after %delay if %value#1 : i1
  %y = llhd.prb %q : i1
  hw.output %y : i1
}
"""
result = command(dual, 'lower-processes')
require(b'seq.clock_inv', result)
expect(result.count(b'preset 1'), 2, 'dual-edge presets')
expect(b'llhd.' in command(result, 'resolve-signals'), False, 'resolved dual-edge signals')
command(dual.replace(b'0ns', b'2ns'), 'lower-processes', fail=b'delayed driver')
edge = dual.replace(b'^resume\n  ^resume:', b"""^resume(%clk : i1)
  ^resume(%past: i1):
    %inv = comb.xor %past, %true : i1
    %rise = comb.and %inv, %clk : i1
    cf.cond_br %rise, ^sample, ^idle(%false, %false : i1, i1)
  ^sample:""")
result = command(edge, 'lower-processes')
require(b'llhd.combinational', result)
require(b'seq.firreg', result)
require(b'preset 1', result)
command(edge.replace(b'comb.and', b'comb.or'), 'lower-processes', fail=b'edge predicate')


# Trigger order is independent of the order of sensitivity operands.
asynchronous = edge.replace(b'in %d: i1', b'in %d: i1, in %rst: i1')
asynchronous = asynchronous.replace(b'(%clk : i1), ^resume(%clk : i1)',
    b'(%clk, %rst : i1, i1), ^resume(%rst, %clk : i1, i1)')
asynchronous = asynchronous.replace(b'^resume(%past: i1):', b'^resume(%prev_rst: i1, %past: i1):')
asynchronous = asynchronous.replace(b'cf.cond_br %rise, ^sample,', b"""%not_rst = comb.xor %prev_rst, %true : i1
    %reset = comb.and %rst, %not_rst : i1
    %trigger = comb.or %reset, %rise : i1
    cf.cond_br %trigger, ^branch,""")
asynchronous = asynchronous.replace(b'^sample:', b"""^branch:
    cf.cond_br %rst, ^idle(%false, %true : i1, i1), ^sample
  ^sample:""")
result = command(asynchronous, 'lower-processes')
require(b'reset async %rst', result)
require(b'seq.to_clock %clk', result)

memory = b"""      hw.module @shared(in %clk : i1, in %we : i1, in %addr : i2, in %data : i8, out y : i8) {
        %delay = llhd.constant_time <0ns, 0d, 1e>
        %empty = hw.aggregate_constant [0 : i8, 0 : i8, 0 : i8, 0 : i8] : !hw.array<4xi8>
        %Memory = llhd.sig %empty : <!hw.array<4xi8>>
        %clock = seq.to_clock %clk
        %zero = hw.constant 0 : i2
        %const = hw.constant 42 : i8
        %true = hw.constant true
        %other = comb.xor %we, %true : i1
        %a = hw.array_inject %probe[%addr], %data : !hw.array<4xi8>, i2
        %mix = comb.mux %we, %a, %probe : !hw.array<4xi8>
        %b = comb.mux %we, %mix, %Memory_0 : !hw.array<4xi8>
        %Memory_0 = seq.firreg %b clock %clock {name = "Memory"} : !hw.array<4xi8>
        llhd.drv %Memory, %Memory_0 after %delay : !hw.array<4xi8>
        %c = hw.array_inject %probe[%zero], %const : !hw.array<4xi8>, i2
        %d = comb.mux %other, %c, %Memory_1 : !hw.array<4xi8>
        %Memory_1 = seq.firreg %d clock %clock {name = "Memory"} : !hw.array<4xi8>
        llhd.drv %Memory, %Memory_1 after %delay : !hw.array<4xi8>
        %probe = llhd.prb %Memory : !hw.array<4xi8>
        %q = hw.array_get %probe[%addr] : !hw.array<4xi8>, i2
        hw.output %q : i8
      }
"""
fused = command(memory, 'resolve-signals')
expect(fused.count(b'seq.firmem.write_port'), 2, 'memory writers')
require(b'seq.firmem.read_port', fused)
command(memory.replace(b'comb.mux %we, %a, %probe', b'comb.mux %other, %a, %probe'),
        'resolve-signals', fail=b'write selector')

sv = b"""module Reg(input logic clk, input logic [7:0] d, output logic [7:0] q);
    initial q = 8'h4f;
    always @(posedge clk) q <= d;
endmodule"""
moore = run(sv, tools / 'circt-verilog', '--format=sv', '--ir-moore', '--mlir-print-debuginfo', '-')
converted = command(moore, 'materialize-initializers')
require(b'initial', run(converted, tools / 'circt-opt'))
require(b'moore.procedure', command(moore, 'inspect-source'))
require(b'moore.nonblocking_assign', command(moore, 'inspect-source-modules'))
expect(b'', command(hw, 'materialize-initializers'), 'no startup values')
command(hw, 'unknown', fail=b'Unknown CIRCT host operation')
command(b'not MLIR', 'inspect', fail=b'Unable to read verified CIRCT module')
command(hw, 'lower-firrtl', fail=b'FIRRTL')
command(magic + b'bad', 'lower-firrtl', fail=b'Unable to read verified CIRCT module')
# Replace only the body, keeping ports, hierarchy and the source signature.
stub_source = b"""hw.module @Leaf<WIDTH: i32 = 8>(in %a : i1, in %d : i8, out ack : i1, out q : i8) {
    %negated = comb.xor %d, %d : i8
    hw.output %a, %negated : i1, i8
}"""
stub = command(stub_source, 'stub-modules', 'Leaf', '2', 'ack', 'signal', 'a', 'q', 'value', '91')
require(b'@Leaf<WIDTH: i32 = 8>', stub)
require(b'hw.constant 91 : i8', stub)
require(b'hw.output %a,', stub)
assert b'comb.xor' not in stub
run(stub, tools / 'circt-opt')
require(b'hw.constant false', command(stub_source, 'stub-modules', 'Leaf', '0'))
for args, error in [
        (('Leaf', '1'), b'Incomplete stub output'),
        (('Missing', '0'), b'Unknown stub module'),
        (('Leaf', '1', 'missing', 'value', '1'), b'Unknown stub output'),
        (('Leaf', '1', 'q', 'signal', 'missing'), b'Unknown stub input'),
        (('Leaf', '1', 'q', 'signal', 'a'), b'Stub type mismatch'),
        (('Leaf', '1', 'q', 'value', '256'), b'Invalid stub literal'),
        (('Leaf', '1', 'q', 'value', '0 : i8'), b'Invalid stub literal')]:
    command(stub_source, 'stub-modules', *args, fail=error)
expect(command(stub, 'hw-summary'), b'DLeaf\0', 'stub module names')
require(b'Lllhd.',command(memory,'hw-summary'))
expect(len(seen), 20, 'covered commands')
print(f'Verified FIRRTL parity and all {len(seen)} worker commands.')
