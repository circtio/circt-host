FIRRTL version 5.1.0
circuit Bridge:%[[{"class":"firrtl.AttributeAnnotation","target":"~Bridge|Bridge","description":"circt_rb_param_v1_4_8_WIDTH"},{"class":"firrtl.transforms.DontTouchAnnotation","target":"~Bridge|Bridge>r"},{"class":"firrtl.AttributeAnnotation","target":"~Bridge|Bridge>r","description":"circt_rb_preset_v1_8_2a"}]]
  public module Bridge: @[example.rb 11:3]
    input clk: Clock
    input rst: AsyncReset
    input enable: UInt<1>
    output q: UInt<8>
    regreset r: UInt<8>, clk, rst, UInt<8>(0) @[example.rb 16:7]
    when enable:
      connect r, tail(add(r, UInt<1>(1)), 1) @[example.rb 18:11]
    connect q, r
