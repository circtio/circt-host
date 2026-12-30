// firtool folds a FIRRTL constant vector into hw.aggregate_constant.
// Pack its verified elements, keeping the named array for simulation and
// debug. The bitcast also avoids packed assignment patterns in Icarus.
class FirrtlRom : private HostRewriter {
  explicit FirrtlRom(MlirOperation op) : HostRewriter(op) { label = "FIRRTL ROM"; }

  MlirAttribute packWords(MlirAttribute fields, MlirType array) {
    auto element = hwArrayTypeGetElementType(array);
    auto depth = hwArrayTypeGetSize(array);
    auto bits = hwGetBitWidth(array);
    // MLIR's IntegerType has a 24-bit width field.
    if (!mlirTypeIsAInteger(element) || depth <= 0 || bits <= 0 || bits >= (1 << 24) ||
        !mlirAttributeIsAArray(fields) || mlirArrayAttrGetNumElements(fields) != depth)
      fail("expected a one-dimensional vector of integer constants");

    auto width = mlirIntegerTypeGetWidth(element);
    std::vector<uint64_t> packed((bits + 63) / 64, 0);
    std::vector<uint64_t> word((width + 63) / 64);
    // HW prints the highest address first. Input and output APInts use
    // little-endian 64-bit limbs, including for a non-byte-aligned element.
    for (intptr_t i = 0; i < depth; ++i) {
      auto field = mlirArrayAttrGetElement(fields, depth - 1 - i);
      if (!mlirAttributeIsAInteger(field) || mlirIntegerAttrGetValueBitWidth(field) != width)
        fail("inconsistent ROM element type");
      mlirIntegerAttrGetValueWords(field, word.data());
      size_t j = i * width / 64;
      unsigned shift = i * width % 64;
      for (auto limb : word) {
        packed[j++] |= limb << shift;
        if (shift && j < packed.size())
          packed[j] |= limb >> (64 - shift);
      }
    }
    return mlirIntegerAttrGetFromWords(mlirIntegerTypeGet(ctx, bits), packed.size(), packed.data());
  }

  void replaceWire(const string &name) {
    if (kind(anchor) != "hw.wire" || !hwTypeIsAArrayType(mlirValueGetType(result(anchor))) ||
        !is(operand(anchor, 0), "hw.aggregate_constant"))
      fail("expected a named constant array");
    auto constant = producer(operand(anchor, 0));
    auto array = mlirValueGetType(result(anchor));
    auto packed = packWords(get(constant, "fields"), array);
    auto data = create("hw.constant", mlirAttributeGetType(packed), {}, {attr("value", packed)});
    auto id = mlirStringAttrGet(ctx, stringRef(name));
    auto rom = create("hw.bitcast", array, {result(data)}, {attr("rhdl.memory", id)});
    // Non-SDK annotations such as "keep" still target the named wire.
    if (mlirAttributeIsNull(mlirOperationGetAttributeByName(anchor, stringRef("sv.attributes")))) {
      mlirValueReplaceAllUsesOfWith(result(anchor), result(rom));
      erase(anchor);
    } else {
      mlirOperationSetOperand(anchor, 0, result(rom));
    }
    if (mlirOpOperandIsNull(mlirValueGetFirstUse(result(constant))))
      erase(constant);
  }

public:
  static void pack(MlirOperation wire, const string &name) {
    FirrtlRom(wire).replaceWire(name);
  }
};
