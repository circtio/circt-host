#loc2 = loc("<stdin>":4:11)
#loc3 = loc("<stdin>":5:11)
#loc4 = loc("<stdin>":6:11)
#loc5 = loc("<stdin>":7:11)
#loc6 = loc("<stdin>":8:12)
module {
  hw.module @Mem(in %clk : !seq.clock loc(#loc2), in %addr : i2 loc(#loc3), in %we : i1 loc(#loc4), in %d : i8 loc(#loc5), out q : i8 loc(#loc6)) {
    %words = seq.firmem 0, 1, undefined, port_order : <4 x 8> loc(#loc7)
    %0 = seq.firmem.read_port %words[%addr], clock %clk : <4 x 8> loc(#loc7)
    seq.firmem.write_port %words[%addr] = %d, clock %clk enable %we : <4 x 8> loc(#loc7)
    hw.output %0 : i8 loc(#loc1)
  } loc(#loc1)
} loc(#loc)
#loc = loc("<stdin>":0:0)
#loc1 = loc("<stdin>":3:10)
#loc7 = loc("<stdin>":9:5)

