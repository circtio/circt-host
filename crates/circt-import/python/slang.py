"""Serialize syntax and type facts from the pinned Slang bindings.

This subprocess has no Moore input or target language. References are local
integer ids so symbol identity survives shadowing and folded expressions can
still be inspected. One body is exported per Slang canonical specialization.
"""
import importlib.metadata
import json
import os
import re
import shlex
import sys

try:
    if importlib.metadata.version("pyslang") != "10.0.0":
        raise ImportError
    import pyslang as sv
except (ImportError, importlib.metadata.PackageNotFoundError):
    sys.exit("Source import requires pyslang==10.0.0. Set CIRCT_SLANG_PYTHON to the matching interpreter.")


def unparen(syntax):
    while isinstance(syntax, sv.ParenthesizedExpressionSyntax):
        syntax = syntax.expression
    return syntax


def cast(node, facts):
    syntax = unparen(node.syntax)
    facts["implicit"] = node.isImplicit
    facts["conversion"] = node.conversionKind.name
    if not isinstance(syntax, (sv.CastExpressionSyntax, sv.SignedCastExpressionSyntax)):
        return
    facts["cast"] = syntax.kind.name
    if isinstance(syntax, sv.SignedCastExpressionSyntax):
        inner = unparen(syntax.inner)
    else:
        inner = unparen(syntax.right)
        size = unparen(syntax.left)
        facts["size_kind"] = size.kind.name
        if isinstance(size, sv.IdentifierNameSyntax):
            facts["size_identifier"] = size.identifier.valueText
        if isinstance(size, sv.IntegerTypeSyntax):
            facts["size_integer"] = True
            facts["size_dimensions"] = str(size.dimensions).strip()
    facts["inner_kind"] = inner.kind.name
    facts["inner_matches"] = inner == unparen(node.operand.syntax)


def integer(value, fields, key):
    if not isinstance(value, sv.SVInt):
        fields[key] = "nonintegral"
    elif value.hasUnknown:
        fields[key] = "unknown"
    else:
        fields[key] = str(int(value))


class Body:
    def __init__(self, design, body):
        self.design = design
        self.body = body
        self.nodes = [{}]
        self.ids = {}
        self.generate = []

    def position(self, loc):
        sm = self.design.sm
        loc = sm.getFullyExpandedLoc(loc)
        return [self.design.path(loc.buffer), sm.getLineNumber(loc), sm.getColumnNumber(loc)]

    def generate_control(self, symbol):
        # Elaboration elides the controlling expression. Retain syntax facts
        # from that expression separately from the chosen block's contents.
        def token(item):
            if isinstance(item, (sv.IdentifierNameSyntax, sv.ScopedNameSyntax)):
                ref = symbol.parentScope.lookupName(str(item).strip())
                if isinstance(ref, (sv.ParameterSymbol, sv.EnumValueSymbol, sv.SubroutineSymbol)):
                    self.generate.append(["symbol", self.node(ref)])
                return sv.VisitAction.Skip
            if isinstance(item, sv.Token):
                value = item.value
                if isinstance(value, sv.SVInt) and value.hasUnknown or isinstance(value, sv.logic_t) and value.isUnknown:
                    self.generate.append(["unknown", self.position(item.location)])
                if item.kind == sv.TokenKind.SystemIdentifier:
                    self.generate.append(["system", self.position(item.location), item.rawText])

        node = symbol.syntax
        if isinstance(node, sv.LoopGenerateSyntax):
            for expr in (node.initialExpr, node.stopExpr, node.iterationExpr):
                expr.visit(token)
        elif node:
            parent = node.parent
            if isinstance(parent, (sv.ElseClauseSyntax, sv.CaseItemSyntax)):
                parent = parent.parent
            if isinstance(parent, (sv.IfGenerateSyntax, sv.CaseGenerateSyntax)):
                parent.condition.visit(token)
            if isinstance(parent, sv.CaseGenerateSyntax):
                for item in parent.items:
                    if isinstance(item, sv.StandardCaseItemSyntax):
                        for expr in item.expressions:
                            if isinstance(expr, sv.ExpressionSyntax):
                                expr.visit(token)

    def members(self, scope, blocks=()):
        if isinstance(scope, sv.GenerateBlockSymbol):
            blocks = (*blocks, self.position(scope.location))
        for sym in scope:
            if isinstance(sym, (sv.GenerateBlockSymbol, sv.GenerateBlockArraySymbol)):
                self.generate_control(sym)
            if isinstance(sym, sv.GenerateBlockArraySymbol):
                for block in sym.entries:
                    if not block.isUninstantiated:
                        yield from self.members(block, blocks)
            elif isinstance(sym, sv.GenerateBlockSymbol):
                if not sym.isUninstantiated:
                    yield from self.members(sym, blocks)
            elif isinstance(sym, sv.InstanceArraySymbol):
                yield from self.members(sym.elements, blocks)
            else:
                index = self.node(sym)
                if blocks and isinstance(sym, sv.ProceduralBlockSymbol) and sym.syntax:
                    span = sym.syntax.sourceRange
                    self.nodes[index]["generated"] = {
                        "blocks": blocks, "first": self.position(span.start),
                        "last": self.position(span.end),
                    }
                yield index

    def dimensions(self, node, facts):
        decl = node.declaredType
        aliases = []
        while decl and isinstance(decl.typeSyntax, sv.NamedTypeSyntax) and isinstance(decl.type, sv.TypeAliasType):
            aliases.append(self.node(decl.type))
            decl = decl.type.targetType
        if aliases:
            facts["aliases"] = aliases
        if decl and isinstance(decl.typeSyntax, (sv.ImplicitTypeSyntax, sv.IntegerTypeSyntax)):
            facts["dimensions"] = str(decl.typeSyntax.dimensions)

    def symbol(self, node, f):
        f["name"] = node.name
        f["path"] = node.hierarchicalPath
        if isinstance(node, sv.ParameterSymbol):
            f["local"] = node.isLocalParam
            f["overridden"] = node.isOverridden
            f["predefined"] = node.type.isPredefinedInteger
            syntax = node.declaredType.typeSyntax
            f["type_syntax"] = str(syntax).strip()
            if isinstance(syntax, sv.ImplicitTypeSyntax):
                f["implicit_sign"] = syntax.signing.kind.name
                f["implicit_dimensions"] = str(syntax.dimensions).strip()
            if getattr(node.syntax, "initializer", None):
                f["default"] = str(node.syntax.initializer.expr).strip()
        if isinstance(node, (sv.ParameterSymbol, sv.EnumValueSymbol)):
            integer(node.value.value, f, "value")
        if isinstance(node, (sv.VariableSymbol, sv.NetSymbol, sv.FormalArgumentSymbol)):
            self.dimensions(node, f)
            if not node.type.isIntegral:
                f["type_name"] = str(node.type)
        if isinstance(node, (sv.PortSymbol, sv.VariableSymbol, sv.NetSymbol, sv.ParameterSymbol,
                             sv.EnumValueSymbol, sv.FormalArgumentSymbol)):
            f["initializer"] = self.node(node.initializer)
        if isinstance(node, (sv.NetSymbol, sv.ContinuousAssignSymbol)):
            f["delay"] = self.node(node.delay)
        if isinstance(node, sv.VariableSymbol):
            f["lifetime"] = node.lifetime.name
        if isinstance(node, sv.PortSymbol):
            f["internal"] = self.node(node.internalSymbol)
            f["direction"] = node.direction.name
        if isinstance(node, sv.ContinuousAssignSymbol):
            f["assignment"] = self.node(node.assignment)
        if isinstance(node, sv.ProceduralBlockSymbol):
            f["procedure"] = node.procedureKind.name
            f["body"] = self.node(node.body)
        if isinstance(node, sv.FormalArgumentSymbol):
            f["direction"] = node.direction.name
        if isinstance(node, sv.SubroutineSymbol):
            f["arguments"] = [self.node(a) for a in node.arguments]
            f["result"] = self.node(next((x for x in node if x.name == node.name), None))
            f["return_width"] = node.returnType.bitWidth
            f["body"] = self.node(node.body)
        if isinstance(node, sv.InstanceSymbol):
            f["array"] = list(node.arrayPath)
            f["definition"] = node.definition.name
            f["parameters"] = [self.node(p) for p in node.body.parameters]
            f["connections"] = [[self.node(c.port), self.node(c.expression)] for c in node.portConnections]
            f["body"] = self.design.body_id(node)

    def expression(self, node, f):
        if node.constant is not None:
            integer(node.constant.value, f, "constant")
        if isinstance(node, sv.NamedValueExpression):
            f["symbol"] = self.node(node.symbol)
        elif isinstance(node, (sv.IntegerLiteral, sv.UnbasedUnsizedIntegerLiteral)):
            integer(node.value, f, "value")
        elif isinstance(node, sv.ConversionExpression):
            f["operand"] = self.node(node.operand)
            cast(node, f)
        elif isinstance(node, sv.AssignmentExpression):
            f["compound"] = node.isCompound
            f["nonblocking"] = node.isNonBlocking
            f["timing"] = self.node(node.timingControl)
        elif isinstance(node, sv.ElementSelectExpression):
            f["selector"] = self.node(node.selector)
            f["value"] = self.node(node.value)
        elif isinstance(node, sv.RangeSelectExpression):
            f["value"] = self.node(node.value)
            f["selection"] = node.selectionKind.name
            f["left_text"] = str(node.left.syntax)
            f["right_text"] = str(node.right.syntax)
        elif isinstance(node, sv.ReplicationExpression):
            f["count"] = self.node(node.count)
            f["concat"] = self.node(node.concat)
        elif isinstance(node, sv.ConcatenationExpression):
            f["operands"] = [self.node(x) for x in node.operands]
        elif isinstance(node, sv.UnaryExpression):
            f["operand"] = self.node(node.operand)
        elif isinstance(node, sv.CallExpression):
            f["system"] = node.isSystemCall
            f["callee"] = node.subroutineName
            if not node.isSystemCall:
                f["subroutine"] = self.node(node.subroutine)
            f["arguments"] = [self.node(x) for x in node.arguments]
        if isinstance(node, (sv.BinaryExpression, sv.UnaryExpression)):
            f["op"] = node.op.name
        if isinstance(node, (sv.BinaryExpression, sv.AssignmentExpression, sv.ConditionalExpression, sv.RangeSelectExpression)):
            f["left"] = self.node(node.left)
            f["right"] = self.node(node.right)

    def label(self, expr):
        index = self.node(expr)
        # .constant may be empty for a case item even when eval can
        # materialize a typed pattern with individual X and Z positions.
        context = sv.ASTContext(self.body, sv.LookupLocation.max)
        value = expr.eval(sv.EvalContext(context))
        if value and value.hasUnknown():
            pattern = value.value
            self.nodes[index]["fields"]["pattern"] = (
                "".join(str(pattern[i]) for i in range(pattern.bitWidth))
                if isinstance(pattern, sv.SVInt) else "nonintegral")
        return index

    def statement(self, node, f):
        if isinstance(node, sv.CaseStatement):
            f["mode"] = node.condition.name
            f["expr"] = self.node(node.expr)
            f["items"] = [[[self.label(e) for e in i.expressions], self.node(i.stmt)] for i in node.items]
            f["default"] = self.node(node.defaultCase)
        elif isinstance(node, sv.BlockStatement):
            f["body"] = self.node(node.body)
        elif isinstance(node, sv.ConditionalStatement):
            f["yes"] = self.node(node.ifTrue)
            f["no"] = self.node(node.ifFalse)
        elif isinstance(node, sv.ExpressionStatement):
            f["expr"] = self.node(node.expr)
        elif isinstance(node, sv.VariableDeclStatement):
            f["symbol"] = self.node(node.symbol)
        elif isinstance(node, sv.ForLoopStatement):
            f["variables"] = [self.node(x) for x in node.loopVars]
            f["initializers"] = [self.node(x) for x in node.initializers]
            f["steps"] = [self.node(x) for x in node.steps]
            f["stop"] = self.node(node.stopExpr)
            f["body"] = self.node(node.body)
        elif isinstance(node, sv.TimedStatement):
            f["timing"] = self.node(node.timing)
            f["stmt"] = self.node(node.stmt)
        elif node.kind.name == "List":
            f["list"] = [self.node(x) for x in node.list]

    def node(self, node):
        if node is None:
            return 0
        if node in self.ids:
            return self.ids[node]
        index = self.ids[node] = len(self.nodes)
        f = {}
        loc = node.location if hasattr(node, "location") else node.sourceRange.start
        record = {"kind": node.kind.name, "position": self.position(loc), "fields": f}
        self.nodes.append(record)
        if isinstance(node, sv.Expression) or isinstance(node, (sv.ValueSymbol, sv.PortSymbol)):
            ty = node.type
            record["bits"] = ty.bitWidth
            if ty.isSigned:
                record["signed"] = True
            if ty.hasFixedRange and (ty.isArray or ty.isIntegral):
                bounds = ty.fixedRange
                if bounds.left != ty.bitWidth - 1 or bounds.right != 0:
                    f["bounds"] = [bounds.left, bounds.right]
            if ty.isUnpackedArray:
                f["unpacked"] = True
                f["element_width"] = ty.elementType.bitWidth
                f["integral"] = ty.elementType.isIntegral
        if isinstance(node, sv.Symbol):
            self.symbol(node, f)
        elif isinstance(node, sv.Expression):
            self.expression(node, f)
        elif isinstance(node, sv.Statement):
            self.statement(node, f)
        elif isinstance(node, sv.SignalEventControl):
            f["edge"] = node.edge.name
            f["expr"] = self.node(node.expr)
            f["iff"] = self.node(node.iffCondition)
        elif isinstance(node, sv.EventListControl):
            f["events"] = [self.node(x) for x in node.events]
        if isinstance(node, (sv.ConditionalExpression, sv.ConditionalStatement)):
            f["conditions"] = [[self.node(c.expr), bool(c.pattern)] for c in node.conditions]

        # Preserve Slang's original traversal order independently of named
        # fields. Symbol references may cycle, but syntax children are a tree.
        if not isinstance(node, (sv.InstanceSymbol, sv.InstanceBodySymbol)):
            children = []

            def child(value):
                if value != node:
                    children.append(self.node(value))
                    return sv.VisitAction.Skip
            node.visit(child)
            if children:
                record["children"] = children
        return index

    def read(self):
        body = self.body
        definition = body.definition
        symbols = list(self.members(body))
        traversal = []

        def visit(node):
            if isinstance(node, sv.InstanceBodySymbol):
                return
            traversal.append(self.node(node))
            if isinstance(node, sv.InstanceSymbol):
                return sv.VisitAction.Skip

        body.visit(visit)
        return {
            "path": body.hierarchicalPath, "definition": definition.name,
            "position": self.position(definition.location),
            "ports": [self.node(p) for p in body.portList], "symbols": symbols,
            "parameters": [self.node(p) for p in body.parameters],
            "traversal": traversal, "generate": self.generate, "nodes": self.nodes,
        }


class Design:
    def __init__(self, req):
        driver = self.driver = sv.Driver()
        driver.addStandardArgs()
        args = ["slang", "--top", req["top"], *req["options"], req["path"]]
        if not (driver.parseCommandLine(shlex.join(args)) and driver.processOptions() and driver.parseAllSources()):
            sys.exit("Slang could not read the translation unit")
        self.sm = driver.sourceManager
        self.compilation = driver.createCompilation()
        root = self.compilation.getRoot()
        driver.reportCompilation(self.compilation, True)
        if any(d.isError() for d in self.compilation.getAllDiagnostics()):
            driver.reportDiagnostics(True)
            sys.exit("Slang elaboration failed")
        self.paths = {}
        self.headers = {}
        self.bodies = []
        self.ids = {}
        self.body_id(root.topInstances[0])

    def path(self, buf):
        if buf not in self.paths:
            self.paths[buf] = os.path.abspath(str(self.sm.getFullPath(buf)))
        return self.paths[buf]

    def body_id(self, instance):
        body = instance.canonicalBody or instance.body
        if body not in self.ids:
            self.ids[body] = len(self.bodies)
            self.bodies.append(body)
        return self.ids[body]

    def emit(self):
        # Dump one body at a time. The caller can process large designs
        # without retaining a second full copy of the elaborated AST.
        sys.stdout.write('{"bodies":[')
        for i, body in enumerate(self.bodies):
            item = Body(self, body).read()
            buf = self.sm.getFullyExpandedLoc(body.definition.location).buffer
            key = self.path(buf)
            if key not in self.headers:
                text = self.sm.getSourceText(buf)
                self.headers[key] = re.match(r"(?:\s*(?:\x60timescale[^\n]*|//[^\n]*|/\*[\s\S]*?\*/))*", text).group()
            if i:
                sys.stdout.write(",")
            sys.stdout.write(json.dumps(item, separators=(",", ":")))
        sys.stdout.write('],"headers":')
        json.dump(self.headers, sys.stdout)
        sys.stdout.write("}")


Design(json.load(sys.stdin)).emit()
