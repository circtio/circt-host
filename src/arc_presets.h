// ARC lowers presets through hw.constant, which requires integer storage.
// Change the internal register type on the backend's private module. Cloning
// preserves its symbol, name, source location, reset kind and preset bits.
class ArcPreset : private HostRewriter {
  explicit ArcPreset(MlirOperation op) : HostRewriter(op) {
    label = "Arcilator state initialization";
  }

  // ARC starts clock histories low. A tied-high clock would incorrectly
  // sample every register and write port once at time zero. Give only
  // these event operands an idle clock. Data uses such as seq.from_clock
  // must still see the actual level.
  bool suppressStartupEdge() {
    auto low = mlirAttributeParseGet(ctx, stringRef("#seq<clock_constant low> : !seq.clock"));
    if (mlirAttributeIsNull(low))
      fail("cannot construct constant clock");
    if (mlirAttributeEqual(get(anchor, "value"), low))
      return false;

    auto clock = result(anchor);
    MlirValue idle{};
    for (auto op : users(clock)) {
      auto name = kind(op);
      unsigned index;
      if (name == "seq.firreg" || name == "seq.compreg" || name == "seq.compreg.ce")
        index = 1;
      else if (name == "seq.firmem.read_port" || name == "seq.firmem.write_port" ||
               name == "seq.firmem.read_write_port")
        index = 2;
      else
        continue;
      if (!mlirValueEqual(operand(op, index), clock))
        continue;
      if (mlirValueIsNull(idle))
        idle = result(create("seq.const_clock", mlirValueGetType(clock), {}, {attr("value", low)}));
      mlirOperationSetOperand(op, index, idle);
    }
    return !mlirValueIsNull(idle);
  }

  void pack() {
    auto array = mlirValueGetType(result(anchor));
    auto width = hwGetBitWidth(array);
    if (width <= 0 || width > UINT32_MAX)
      fail("expected packed storage with a known width");
    auto word = mlirIntegerTypeGet(ctx, width);
    auto count = mlirOperationGetNumOperands(anchor);
    if (count != 2 && count != 4)
      fail("unexpected seq.firreg operands");

    auto data = result(create("hw.bitcast", word, {operand(anchor, 0)}));
    auto reg = mlirOperationClone(anchor);
    mlirOperationSetOperand(reg, 0, data);
    if (count == 4) {
      auto reset = result(create("hw.bitcast", word, {operand(anchor, 3)}));
      mlirOperationSetOperand(reg, 3, reset);
    }
    mlirValueSetType(result(reg), word);
    mlirBlockInsertOwnedOperationBefore(mlirOperationGetBlock(anchor), anchor, reg);
    auto unpacked = result(create("hw.bitcast", array, {result(reg)}));
    mlirValueReplaceAllUsesOfWith(result(anchor), unpacked);
    erase(anchor);
  }

public:
  static void prepare(MlirOperation root) {
    std::vector<MlirOperation> registers;
    bool changed = false;
    for (auto mod : modules(root)) {
      if (kind(mod) != "hw.module")
        continue;
      auto block = mlirRegionGetFirstBlock(mlirOperationGetRegion(mod, 0));
      for (auto op = mlirBlockGetFirstOperation(block); !mlirOperationIsNull(op);
           op = mlirOperationGetNextInBlock(op)) {
        auto name = kind(op);
        if (name == "seq.const_clock")
          changed |= ArcPreset(op).suppressStartupEdge();
        else if (name == "seq.firreg" && hwTypeIsAArrayType(mlirValueGetType(result(op))) &&
                 !mlirAttributeIsNull(mlirOperationGetAttributeByName(op, stringRef("preset"))))
          registers.push_back(op);
      }
    }
    if (registers.empty() && !changed)
      return;
    for (auto reg : registers)
      ArcPreset(reg).pack();
    project(root, 0, nullptr);
  }
};
