// FIRRTL specializes modules and has no independent register power-on value.
// Recover those properties from annotations on the lowered operations. Never
// associate annotations by a printed SSA name or by the order of definitions.
class FirrtlAttributes : private HostRewriter {
  std::unordered_map<string, MlirAttribute> parameters;
  std::vector<MlirOperation> instances;
  std::vector<std::pair<MlirOperation, string>> roms;

  explicit FirrtlAttributes(MlirOperation root) : HostRewriter(root) {}

  // Values are encoded as "<decimal width>_<hex bits>". Parse 64-bit limbs
  // directly so a wide register or a packed RAM image remains exact.
  MlirAttribute integer(std::string_view data, int64_t expected = -1, bool isSigned = false) {
    auto sep = data.find('_');
    if (sep == data.npos)
      fail("missing bit width");
    unsigned bits = 0;
    auto width = std::from_chars(data.data(), data.data() + sep, bits);
    if (width.ec != std::errc() || width.ptr != data.data() + sep || !bits ||
        bits >= (1u << 24) || (expected >= 0 && bits != expected))
      fail("invalid bit width");
    data.remove_prefix(sep + 1);
    if (data.empty() || data.size() > (bits + 3) / 4)
      fail("invalid value length");
    std::vector<uint64_t> words((bits + 63) / 64);
    for (unsigned i = 0; !data.empty(); ++i) {
      auto count = std::min<size_t>(data.size(), 16);
      auto end = data.data() + data.size();
      auto result = std::from_chars(end - count, end, words[i], 16);
      if (result.ec != std::errc() || result.ptr != end)
        fail("invalid hexadecimal value");
      data.remove_suffix(count);
    }
    if ((bits % 64) && (words.back() >> (bits % 64)))
      fail("value exceeds bit width");
    auto type = isSigned ? mlirIntegerTypeSignedGet(ctx, bits) : mlirIntegerTypeGet(ctx, bits);
    return mlirIntegerAttrGetFromWords(type, words.size(), words.data());
  }

  void preset(MlirOperation op, std::string_view data) {
    label = "FIRRTL preset";
    if (kind(op) != "seq.firreg" ||
        !mlirAttributeIsNull(mlirOperationGetAttributeByName(op, stringRef("preset"))))
      fail("expected one power-on value on a register");
    auto bits = hwGetBitWidth(mlirValueGetType(result(op)));
    if (bits <= 0)
      fail("expected a fixed-width register");
    mlirOperationSetAttributeByName(op, stringRef("preset"), integer(data, bits));
  }

  MlirAttribute parameter(MlirOperation op, std::string_view data) {
    label = "FIRRTL parameter";
    // A negative Ruby binding is signed. A signless parameter with the
    // same bits (for example a mask) must retain its non-negative value.
    bool isSigned = !data.empty() && data.front() == 's';
    if (isSigned)
      data.remove_prefix(1);
    auto sep = data.find('_');
    if (sep != data.npos)
      sep = data.find('_', sep + 1);
    if (kind(op) != "hw.module" || sep == data.npos || sep + 1 == data.size())
      fail("expected a named module parameter");
    auto name = data.substr(sep + 1);
    auto value = integer(data.substr(0, sep), -1, isSigned);
    return hwParamDeclAttrGet(mlirStringRefCreate(name.data(), name.size()),
                              mlirAttributeGetType(value), value);
  }

  void restore(MlirOperation op) {
    auto key = stringRef("sv.attributes");
    auto attrs = mlirOperationGetAttributeByName(op, key);
    if (mlirAttributeIsNull(attrs) || !mlirAttributeIsAArray(attrs))
      return;
    constexpr std::string_view init = "circt_rb_preset_v1_";
    constexpr std::string_view param = "circt_rb_param_v1_";
    constexpr std::string_view rom = "circt_rb_rom_v1_";
    std::vector<MlirAttribute> keep, declarations;
    auto count = mlirArrayAttrGetNumElements(attrs);
    for (intptr_t i = 0; i < count; ++i) {
      auto attr = mlirArrayAttrGetElement(attrs, i);
      if (!svAttrIsASVAttributeAttr(attr)) {
        keep.push_back(attr);
        continue;
      }
      auto raw = svSVAttributeAttrGetName(attr);
      std::string_view name(raw.data, raw.length);
      if (name.substr(0, init.size()) == init)
        preset(op, name.substr(init.size()));
      else if (name.substr(0, param.size()) == param)
        declarations.push_back(parameter(op, name.substr(param.size())));
      else if (name.substr(0, rom.size()) == rom) {
        if (name.size() == rom.size() || (!roms.empty() && mlirOperationEqual(roms.back().first, op)))
          throw std::runtime_error("Invalid FIRRTL ROM annotation at " + location(op));
        roms.emplace_back(op, name.substr(rom.size()));
      } else
        keep.push_back(attr);
    }
    if (keep.size() == static_cast<size_t>(count))
      return;
    if (keep.empty())
      mlirOperationRemoveAttributeByName(op, key);
    else
      mlirOperationSetAttributeByName(op, key, mlirArrayAttrGet(ctx, keep.size(), keep.data()));
    if (!declarations.empty()) {
      auto values = mlirArrayAttrGet(ctx, declarations.size(), declarations.data());
      parameters.emplace(attribute(get(op, "sym_name")), values);
      mlirOperationSetAttributeByName(op, stringRef("parameters"), values);
    }
  }

  void run() {
    for (auto mod : modules(anchor)) {
      if (kind(mod) != "hw.module")
        continue;
      restore(mod);
      auto block = mlirRegionGetFirstBlock(mlirOperationGetRegion(mod, 0));
      for (auto op = mlirBlockGetFirstOperation(block); !mlirOperationIsNull(op);
           op = mlirOperationGetNextInBlock(op)) {
        if (kind(op) == "hw.instance")
          instances.push_back(op);
        restore(op);
      }
    }
    // Each specialized module represents a single binding. Propagate its
    // defaults to every instantiation after all modules have been visited.
    for (auto op : instances) {
      auto found = parameters.find(attribute(get(op, "moduleName")));
      if (found != parameters.end())
        mlirOperationSetAttributeByName(op, stringRef("parameters"), found->second);
    }
    for (const auto &rom : roms)
      FirrtlRom::pack(rom.first, rom.second);
    project(anchor, 0, nullptr);
  }

public:
  static void apply(MlirOperation root) { FirrtlAttributes(root).run(); }
};
