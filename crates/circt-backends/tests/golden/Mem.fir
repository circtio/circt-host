FIRRTL version 5.1.0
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
