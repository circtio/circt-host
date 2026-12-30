// A separate wire format keeps the compact, flattened HW reader unchanged.
// IDs are local to one verified module, including forward SSA uses and branches.
class SourceView {
  std::unordered_map<const void *, uint32_t> values, blocks;

  uint32_t valueID(MlirValue value) {
    return values.emplace(value.ptr, values.size()).first->second;
  }

  uint32_t blockID(MlirBlock block) {
    return blocks.emplace(block.ptr, blocks.size()).first->second;
  }

  static void sourceType(MlirType t) {
    string spelling;
    mlirTypePrint(t, append, &spelling);
    field(spelling);
    if (mlirTypeIsAInteger(t)) {
      field(mlirIntegerTypeIsSigned(t) ? "sint" : mlirIntegerTypeIsUnsigned(t) ? "uint" : "integer");
      number(1 + mlirIntegerTypeGetWidth(t));
      return;
    }
    const char *tag = nullptr;
    if (firrtlTypeIsAUInt(t))
      tag = "uint";
    else if (firrtlTypeIsASInt(t))
      tag = "sint";
    else if (firrtlTypeIsAClock(t))
      tag = "clock";
    else if (firrtlTypeIsAAsyncReset(t))
      tag = "async_reset";
    else if (firrtlTypeIsAReset(t))
      tag = "reset";
    else if (firrtlTypeIsAAnalog(t))
      tag = "analog";
    else if (firrtlTypeIsAVector(t))
      tag = "vector";
    else if (firrtlTypeIsABundle(t))
      tag = "bundle";
    if (!tag) {
      field(str(mlirDialectGetNamespace(mlirTypeGetDialect(t))) == "moore" ? "moore" : "other");
      number(0);
      return;
    }
    field(tag);
    // Width 0 is legal in FIRRTL. Encode an uninferred width (-1) as 0.
    number(firrtlTypeGetBitWidth(t, true) + 1);
    if (firrtlTypeIsAVector(t)) {
      number(firrtlTypeGetVectorNumElements(t));
      sourceType(firrtlTypeGetVectorElement(t));
    } else if (firrtlTypeIsABundle(t)) {
      auto size = firrtlTypeGetBundleNumFields(t);
      number(size);
      for (size_t i = 0; i < size; ++i) {
        FIRRTLBundleField item;
        if (!firrtlTypeGetBundleFieldByIndex(t, i, &item))
          throw std::runtime_error("Invalid FIRRTL bundle field");
        field(str(mlirIdentifierStr(item.name)));
        number(item.isFlip);
        sourceType(item.type);
      }
    }
  }

  static void sourceAttr(MlirAttribute a) {
    if (mlirAttributeIsAArray(a)) {
      number(1);
      auto count = mlirArrayAttrGetNumElements(a);
      number(count);
      for (intptr_t i = 0; i < count; ++i)
        sourceAttr(mlirArrayAttrGetElement(a, i));
    } else if (mlirAttributeIsADictionary(a)) {
      number(2);
      auto count = mlirDictionaryAttrGetNumElements(a);
      number(count);
      for (intptr_t i = 0; i < count; ++i) {
        auto item = mlirDictionaryAttrGetElement(a, i);
        field(str(mlirIdentifierStr(item.name)));
        sourceAttr(item.attribute);
      }
    } else if (mlirAttributeIsAInteger(a)) {
      number(3);
      auto type = mlirAttributeGetType(a);
      number(mlirTypeIsAInteger(type) && mlirIntegerTypeIsSigned(type));
      number(mlirIntegerAttrGetValueBitWidth(a));
      std::vector<uint64_t> words(mlirIntegerAttrGetValueNumWords(a));
      mlirIntegerAttrGetValueWords(a, words.data());
      number(words.size());
      for (auto word : words) {
        number(static_cast<uint32_t>(word));
        number(word >> 32);
      }
    } else if (mlirAttributeIsADenseBoolArray(a) || mlirAttributeIsADenseI32Array(a)) {
      number(4);
      auto count = mlirDenseArrayGetNumElements(a);
      number(count);
      for (intptr_t i = 0; i < count; ++i)
        number(mlirAttributeIsADenseBoolArray(a) ? mlirDenseBoolArrayGetElement(a, i)
                                                 : static_cast<uint32_t>(mlirDenseI32ArrayGetElement(a, i)));
    } else {
      number(0);
      field(attribute(a));
    }
  }

  static void sourceAttrs(MlirOperation op) {
    auto count = mlirOperationGetNumAttributes(op);
    number(count);
    for (intptr_t i = 0; i < count; ++i) {
      auto attr = mlirOperationGetAttribute(op, i);
      field(str(mlirIdentifierStr(attr.name)));
      sourceAttr(attr.attribute);
    }
  }

  static void ports(MlirOperation op, const string &name) {
    if (name == "moore.module") {
      auto mod = mlirTypeAttrGetValue(get(op, "module_type"));
      auto count = hwModuleTypeGetNumInputs(mod) + hwModuleTypeGetNumOutputs(mod);
      number(count);
      for (intptr_t i = 0; i < count; ++i) {
        HWModulePort port;
        hwModuleTypeGetPort(mod, i, &port);
        field(attribute(port.name));
        field(port.dir == Input ? "in" : port.dir == Output ? "out" : "inout");
        sourceType(port.type);
      }
    } else if (name == "firrtl.module" || name == "firrtl.extmodule") {
      auto names = get(op, "portNames");
      auto directions = get(op, "portDirections");
      auto types = get(op, "portTypes");
      auto count = mlirArrayAttrGetNumElements(names);
      number(count);
      for (intptr_t i = 0; i < count; ++i) {
        field(attribute(mlirArrayAttrGetElement(names, i)));
        field(mlirDenseBoolArrayGetElement(directions, i) ? "out" : "in");
        sourceType(mlirTypeAttrGetValue(mlirArrayAttrGetElement(types, i)));
      }
    } else {
      number(0);
    }
  }

  void value(MlirValue v) {
    number(valueID(v));
    sourceType(mlirValueGetType(v));
  }

  void region(MlirRegion r) {
    auto first = mlirRegionGetFirstBlock(r);
    size_t count = 0;
    for (auto b = first; !mlirBlockIsNull(b); b = mlirBlockGetNextInRegion(b))
      ++count;
    number(count);
    for (auto b = first; !mlirBlockIsNull(b); b = mlirBlockGetNextInRegion(b)) {
      number(blockID(b));
      auto args = mlirBlockGetNumArguments(b);
      number(args);
      for (intptr_t i = 0; i < args; ++i) {
        auto arg = mlirBlockGetArgument(b, i);
        value(arg);
        auto loc = mlirValueGetLocation(arg);
        string label;
        mlirLocationPrint(loc, append, &label);
        field(label);
        spans(loc);
      }
      auto start = mlirBlockGetFirstOperation(b);
      size_t n = 0;
      for (auto op = start; !mlirOperationIsNull(op); op = mlirOperationGetNextInBlock(op))
        ++n;
      number(n);
      for (auto op = start; !mlirOperationIsNull(op); op = mlirOperationGetNextInBlock(op))
        operation(op);
    }
  }

  void operation(MlirOperation op) {
    auto name = kind(op);
    field(name);
    field(location(op));
    spans(mlirOperationGetLocation(op));
    sourceAttrs(op);
    ports(op, name);
    auto inputs = mlirOperationGetNumOperands(op);
    number(inputs);
    for (intptr_t i = 0; i < inputs; ++i)
      number(valueID(mlirOperationGetOperand(op, i)));
    auto results = mlirOperationGetNumResults(op);
    number(results);
    for (intptr_t i = 0; i < results; ++i)
      value(mlirOperationGetResult(op, i));
    auto successors = mlirOperationGetNumSuccessors(op);
    number(successors);
    for (intptr_t i = 0; i < successors; ++i)
      number(blockID(mlirOperationGetSuccessor(op, i)));
    auto regions = mlirOperationGetNumRegions(op);
    number(regions);
    for (intptr_t i = 0; i < regions; ++i)
      region(mlirOperationGetRegion(op, i));
  }

  // Emit only source landmarks. Large source audits should not allocate an
  // SSA map or materialize the module's expression DAG in the Ruby process.
  static void landmarks(MlirOperation op, unsigned depth) {
    auto name = kind(op);
    if (name == "moore.module" || name == "moore.instance" ||
        name == "moore.procedure" || name == "moore.detect_event" ||
        name == "moore.assign" || name == "moore.blocking_assign" ||
        name == "moore.nonblocking_assign" || name == "firrtl.module" ||
        name == "firrtl.extmodule" || name == "firrtl.instance" ||
        name == "firrtl.connect" || name == "firrtl.matchingconnect") {
      field(name);
      number(depth);
      spans(mlirOperationGetLocation(op));
      sourceAttrs(op);
      ports(op, name);
    }
    for (intptr_t i = 0; i < mlirOperationGetNumRegions(op); ++i) {
      auto r = mlirOperationGetRegion(op, i);
      for (auto b = mlirRegionGetFirstBlock(r); !mlirBlockIsNull(b); b = mlirBlockGetNextInRegion(b))
        for (auto child = mlirBlockGetFirstOperation(b); !mlirOperationIsNull(child);
             child = mlirOperationGetNextInBlock(child))
          landmarks(child, depth + 1);
    }
  }

public:
  void inspect(MlirOperation root) {
    field("CIRCT-SOURCE-1");
    operation(root);
  }

  void summarize(MlirOperation root) {
    field("CIRCT-SOURCE-MODULES-1");
    landmarks(root, 0);
    field("");
  }
};
