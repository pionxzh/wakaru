use crate::common::{self, assert_eq_normalized, render, render_pipeline_until, render_rule};
use swc_core::common::GLOBALS;
use swc_core::ecma::visit::VisitMutWith;
use wakaru_core::rules::UnPrototypeClass;

fn apply(input: &str) -> String {
    GLOBALS.set(&Default::default(), || {
        use swc_core::common::{sync::Lrc, FileName, SourceMap};
        use swc_core::ecma::codegen::{text_writer::JsWriter, Config, Emitter};
        use swc_core::ecma::parser::{lexer::Lexer, EsSyntax, Parser, StringInput, Syntax};

        let cm: Lrc<SourceMap> = Default::default();
        let fm = cm.new_source_file(
            FileName::Custom("test.js".to_string()).into(),
            input.to_string(),
        );
        let lexer = Lexer::new(
            Syntax::Es(EsSyntax {
                jsx: true,
                ..Default::default()
            }),
            Default::default(),
            StringInput::from(&*fm),
            None,
        );
        let mut parser = Parser::new_from(lexer);
        let mut module = parser.parse_module().expect("parse failed");

        module.visit_mut_with(&mut UnPrototypeClass::default());

        let mut output = Vec::new();
        {
            let mut emitter = Emitter {
                cfg: Config::default().with_minify(false),
                cm: cm.clone(),
                comments: None,
                wr: JsWriter::new(cm, "\n", &mut output, None),
            };
            emitter.emit_module(&module).expect("emit failed");
        }
        String::from_utf8(output).expect("utf-8")
    })
}

fn apply_resolved(input: &str) -> String {
    render_rule(input, |_| UnPrototypeClass::default())
}

// ============================================================
// Basic: function + prototype methods → class
// ============================================================

#[test]
fn enclosing_parameter_preserves_function_constructor() {
    let constructor = "function C(x) { this.x = x; } C.prototype.read = function() { return this.x; }; return new C(1).read();";
    for input in [
        format!("function outer(C) {{ {constructor} }}"),
        format!("const outer = function(C) {{ {constructor} }};"),
        format!("const outer = (C) => {{ {constructor} }};"),
        format!("const outer = ({{ value: C }}) => {{ {constructor} }};"),
        format!("const outer = {{ run(C) {{ {constructor} }} }};"),
        format!("class Outer {{ constructor(C) {{ {constructor} }} }}"),
    ] {
        assert_eq_normalized(&apply_resolved(&input), &input);
    }
}

#[test]
fn parameter_in_outer_scope_does_not_block_nested_class() {
    let input = "function outer(C) { function inner() { function C(x) { this.x = x; } C.prototype.read = function() { return this.x; }; return new C(1); } return inner(); }";
    let output = apply_resolved(input);
    assert!(output.contains("class C"), "{output}");
    let block = "function outer(C) { { function C(x) { this.x = x; } C.prototype.read = function() { return this.x; }; use(C); } return C; }";
    let output = apply_resolved(block);
    assert!(output.contains("class C"), "{output}");
}

#[test]
fn parameter_collision_pipeline_preserves_parseable_output() {
    let output = render("function outer(C) { function C(x) { this.x = x; } C.prototype.read = function() { return this.x; }; return new C(1).read(); } console.log(outer(null));");
    assert!(!output.contains("class C"), "{output}");
    assert!(output.contains("function C"), "{output}");
}

#[test]
fn duplicate_constructor_params_preserve_prototype_shape() {
    let input = r#"
function Foo(a, a) {
    this.value = a;
}
Foo.prototype.run = function() {
    return this.value;
};
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn duplicate_method_params_preserve_prototype_shape() {
    let input = r#"
function Foo(value) {
    this.value = value;
}
Foo.prototype.pick = function(a, a) {
    return a;
};
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn test_basic_prototype_class() {
    let input = r#"
function Foo(name) {
    this.name = name;
}
Foo.prototype.greet = function() {
    return "hello " + this.name;
};
Foo.prototype.getName = function() {
    return this.name;
};
"#;
    let expected = r#"
class Foo {
    constructor(name) {
        this.name = name;
    }
    greet() {
        return "hello " + this.name;
    }
    getName() {
        return this.name;
    }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

// ============================================================
// Empty constructor is omitted
// ============================================================

#[test]
fn test_empty_constructor_omitted() {
    let input = r#"
function Foo() {}
Foo.prototype.run = function() { return true; };
"#;
    let expected = r#"
class Foo {
    run() { return true; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

// ============================================================
// Foo.prototype.constructor = Foo is skipped
// ============================================================

#[test]
fn test_prototype_constructor_skipped() {
    let input = r#"
function Foo(x) { this.x = x; }
Foo.prototype.constructor = Foo;
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
class Foo {
    constructor(x) { this.x = x; }
    getX() { return this.x; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

// ============================================================
// Static methods: Foo.staticMethod = function() {}
// ============================================================

#[test]
fn test_static_methods() {
    let input = r#"
function Foo() {}
Foo.prototype.run = function() {};
Foo.create = function(x) { return new Foo(x); };
"#;
    let expected = r#"
class Foo {
    run() {}
    static create(x) { return new Foo(x); }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

// ============================================================
// Interleaved non-method statements are preserved
// ============================================================

#[test]
fn test_interleaved_statements() {
    let input = r#"
function Foo() {}
Foo.prototype.a = function() { return 1; };
const x = 42;
Foo.prototype.b = function() { return 2; };
"#;
    let expected = r#"
class Foo {
    a() { return 1; }
    b() { return 2; }
}
const x = 42;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn dynamic_computed_method_stays_at_its_original_position() {
    let input = r#"
const Cursor = function(next) {
    this.next = next;
};
Cursor.prototype.toString = function() {
    return "[Cursor]";
};
const iteratorKey = Symbol.iterator;
Cursor.prototype[iteratorKey] = function() {
    return this;
};
"#;
    let expected = r#"
class Cursor {
    constructor(next) {
        this.next = next;
    }
    toString() {
        return "[Cursor]";
    }
}
const iteratorKey = Symbol.iterator;
Cursor.prototype[iteratorKey] = function() {
    return this;
};
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn literal_computed_method_can_recover() {
    let input = r#"
function Cursor(next) {
    this.next = next;
}
Cursor.prototype[1] = function() {
    return this;
};
"#;
    let expected = r#"
class Cursor {
    constructor(next) {
        this.next = next;
    }
    1() {
        return this;
    }
}
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

// ============================================================
// Inheritance via Object.create
// ============================================================

#[test]
fn test_inheritance_object_create() {
    let input = r#"
function Child(name) {
    Parent.call(this, name);
}
Child.prototype = Object.create(Parent.prototype);
Child.prototype.constructor = Child;
Child.prototype.speak = function() { return "hi"; };
"#;
    let expected = r#"
class Child extends Parent {
    constructor(name) {
        super(name);
    }
    speak() { return "hi"; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

// ============================================================
// Inheritance via util.inherits
// ============================================================

#[test]
fn test_inheritance_util_inherits() {
    let input = r#"
function Child(name) {
    Parent.call(this, name);
}
util.inherits(Child, Parent);
Child.prototype.speak = function() { return "hi"; };
"#;
    let expected = r#"
class Child extends Parent {
    constructor(name) {
        super(name);
    }
    speak() { return "hi"; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn inherits_without_parent_call_keeps_prototype_shape() {
    // The constructor never calls `Parent`. A derived class constructor
    // without `super()` throws on `new`, and an empty one omitted as the
    // default constructor would run `Parent`, which the original never ran.
    let input = r#"
function Child(x) {
    this.constructor$(x);
    this.y = 2;
}
util.inherits(Child, Parent);
Child.prototype.sum = function() { return this.x + this.y; };
function Empty() {}
util.inherits(Empty, Parent);
Empty.prototype.get = function() { return 1; };
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn parent_call_after_this_keeps_prototype_shape() {
    // In a derived class `this` is uninitialized until `super()` returns, so
    // each of these constructors would throw on `new` as a class: `this`
    // read before the parent call, a `this` guard, a conditional parent
    // call, an early return, a second parent call, and `this` in the
    // parent call's own arguments.
    let input = r#"
function Late() {
    this.init();
    Parent.call(this, 1);
}
util.inherits(Late, Parent);
Late.prototype.init = function() { this.n = 0; };
function Guarded() {
    if (!(this instanceof Guarded)) {
        return new Guarded();
    }
    Parent.call(this);
}
util.inherits(Guarded, Parent);
Guarded.prototype.run = function() { return 1; };
function Maybe(flag) {
    if (flag) {
        Parent.call(this);
    }
}
util.inherits(Maybe, Parent);
Maybe.prototype.run = function() { return 2; };
function Early(flag) {
    if (flag) return;
    Parent.call(this);
}
util.inherits(Early, Parent);
Early.prototype.run = function() { return 3; };
function Twice() {
    Parent.call(this);
    Parent.call(this);
}
util.inherits(Twice, Parent);
Twice.prototype.run = function() { return 4; };
function SelfArg() {
    Parent.call(this, this.seed);
}
util.inherits(SelfArg, Parent);
SelfArg.prototype.run = function() { return 5; };
"#;
    let output = apply(input);
    assert!(!output.contains("class "), "{output}");
    assert!(!output.contains("super("), "{output}");
}

#[test]
fn inlined_class_call_check_before_parent_call_recovers() {
    // UnClassCallCheck2 strips this guard once the constructor is class
    // syntax, so it is not a `this` read before `super()`.
    let input = r#"
function Child(size) {
    if (!(this instanceof Child)) {
        throw new TypeError("Cannot call a class as a function");
    }
    Parent.call(this, size);
    this.size = size;
}
util.inherits(Child, Parent);
Child.prototype.get = function() { return this.size; };
"#;
    let output = apply(input);
    assert!(output.contains("class Child extends Parent"), "{output}");
    assert!(output.contains("super(size)"), "{output}");
}

#[test]
fn class_call_check_for_another_constructor_still_blocks() {
    let input = r#"
function Child() {
    if (!(this instanceof Other)) {
        throw new TypeError("Cannot call a class as a function");
    }
    Parent.call(this);
}
util.inherits(Child, Parent);
Child.prototype.get = function() { return 1; };
"#;
    let output = apply(input);
    assert!(!output.contains("class Child"), "{output}");
}

#[test]
fn pipeline_named_class_call_check_before_parent_call_recovers() {
    let input = r#"
function _classCallCheck(instance, Constructor) { if (!(instance instanceof Constructor)) throw new TypeError("Cannot call a class as a function"); }
function Base() {}
Base.prototype.base = function() { return 0; };
function Sub(size) {
    _classCallCheck(this, Sub);
    Base.call(this);
    this.size = size;
}
Sub.prototype = Object.create(Base.prototype);
Sub.prototype.constructor = Sub;
Sub.prototype.get = function() { return this.size; };
export { Sub };
"#;
    let output = render(input);
    assert!(output.contains("class Sub extends Base"), "{output}");
    assert!(!output.contains("_classCallCheck(this"), "{output}");
}

#[test]
fn parent_call_after_this_free_statements_recovers() {
    let input = r#"
function Child(options) {
    options = options || {};
    var size = options.size;
    Parent.call(this, size);
    this.size = size;
}
util.inherits(Child, Parent);
Child.prototype.get = function() { return this.size; };
"#;
    let expected = r#"
class Child extends Parent {
    constructor(options) {
        options = options || {};
        var size = options.size;
        super(size);
        this.size = size;
    }
    get() { return this.size; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn pipeline_keeps_constructor_that_uses_this_before_parent_call() {
    let input = r#"
import inherits from "./inherits.js";
import Base from "./base.js";
function Child() {
    this.reset();
    Base.call(this, 64);
}
inherits(Child, Base);
Child.prototype.reset = function() { this.n = 0; };
export default Child;
"#;
    let output = render(input);
    assert!(!output.contains("class Child"), "{output}");
    assert!(output.contains("Base.call(this, 64)"), "{output}");
}

#[test]
fn object_create_subclass_without_parent_call_keeps_prototype_shape() {
    // Buble emits a constructor that never calls the parent when the source
    // class has no `super()` call.
    let input = r#"
var ArraySeq = (function (Base) {
    function ArraySeq(array) {
        this._array = array;
    }
    if (Base) ArraySeq.__proto__ = Base;
    ArraySeq.prototype = Object.create(Base && Base.prototype);
    ArraySeq.prototype.constructor = ArraySeq;
    ArraySeq.prototype.get = function get(i) { return this._array[i]; };
    return ArraySeq;
}(Base));
"#;
    let output = apply(input);
    assert!(!output.contains("class ArraySeq"), "{output}");
    assert!(
        output.contains("ArraySeq.prototype.get = function get"),
        "{output}"
    );
}

#[test]
fn object_create_subclass_with_parent_call_recovers() {
    let input = r#"
var ArraySeq = (function (Base) {
    function ArraySeq(array) {
        Base.call(this);
        this._array = array;
    }
    if (Base) ArraySeq.__proto__ = Base;
    ArraySeq.prototype = Object.create(Base && Base.prototype);
    ArraySeq.prototype.constructor = ArraySeq;
    ArraySeq.prototype.get = function get(i) { return this._array[i]; };
    return ArraySeq;
}(Base));
"#;
    let output = apply(input);
    assert!(output.contains("class ArraySeq extends Base"), "{output}");
    assert!(output.contains("super()"), "{output}");
}

#[test]
fn test_closure_function_expression_classes() {
    // Shape reaching this rule after VarDeclToLetConst normalizes Closure
    // Compiler's safe single-declarator `var` bindings.
    let input = r#"
const Base = function() {};
Base.prototype.greet = function() { return "hi"; };
const Child = function(name) {
    Base.call(this);
    this.name = name;
};
$jscomp.inherits(Child, Base);
Child.prototype.label = function() {
    return this.greet() + " " + this.name;
};
"#;
    let expected = r#"
class Base {
    greet() { return "hi"; }
}
class Child extends Base {
    constructor(name) {
        super();
        this.name = name;
    }
    label() {
        return this.greet() + " " + this.name;
    }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn residual_call_keeps_prototype_constructor_callable() {
    let input = r#"
function Foo() {}
Foo.prototype.start = function() { this.onStart(); };
function make() {
    return Foo.call(this);
}
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn residual_call_through_ident_alias_keeps_prototype_constructor_callable() {
    let input = r#"
function Foo() {}
Foo.prototype.start = function() { this.onStart(); };
var a = Foo;
function make() {
    return a.call(this);
}
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn consumed_parent_call_allows_base_on_a_later_pass() {
    let input = r#"
function Base() {}
Base.prototype.base = function() { return true; };
function Child() {
    Base.call(this);
}
util.inherits(Child, Base);
Child.prototype.child = function() { return this.base(); };
"#;
    let expected = r#"
class Base {
    base() { return true; }
}
class Child extends Base {
    constructor() { super(); }
    child() { return this.base(); }
}
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn test_closure_function_expression_classes_in_pipeline() {
    let input = r#"
var Base = function() {};
Base.prototype.greet = function() { return "hi"; };
var Child = function(name) {
    Base.call(this);
    this.name = name;
};
$jscomp.inherits(Child, Base);
Child.prototype.label = function() { return this.name; };
window.Child = Child;
"#;
    let expected = r#"
class Base {
    greet() { return "hi"; }
}
class Child extends Base {
    constructor(name) {
        super();
        this.name = name;
    }
    label() { return this.name; }
}
window.Child = Child;
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn test_function_expression_class_skips_multiple_declarators() {
    let input = r#"
var Foo = function() {}, unrelated = sideEffect();
Foo.prototype.run = function() { return true; };
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn test_function_expression_class_skips_pre_reference() {
    let input = r#"
use(Foo);
const Foo = function() { this.value = 1; };
Foo.prototype.run = function() { return this.value; };
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn function_expression_class_preserves_block_escaping_var() {
    let input = r#"
function demo(flag) {
    if (flag) {
        var Foo = function() {};
        Foo.prototype.run = function() { return true; };
    }
    return Foo;
}
"#;
    let before = render_pipeline_until(input, "ObjShorthand");
    let after = render_pipeline_until(input, "UnPrototypeClass");
    assert_eq_normalized(&after, &before);
}

#[test]
fn function_expression_class_preserves_var_observed_by_earlier_closure() {
    let input = r#"
function readFoo() { return Foo; }
consume(readFoo());
var Foo = function() {};
Foo.prototype.run = function() { return true; };
"#;
    let before = render_pipeline_until(input, "ObjShorthand");
    let after = render_pipeline_until(input, "UnPrototypeClass");
    assert_eq_normalized(&after, &before);
}

#[test]
fn function_expression_class_ignores_shadowed_pre_reference() {
    let input = r#"
function unrelated(Foo) { return Foo; }
const Foo = function() {};
Foo.prototype.run = function() { return true; };
"#;
    let expected = r#"
function unrelated(Foo) { return Foo; }
class Foo {
    run() { return true; }
}
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn function_expression_class_preserves_unrecognized_interleaved_inheritance() {
    let input = r#"
const Base = function() {};
Base.prototype.base = function() { return true; };
const Child = function() {};
runtime.attachBase(Child, Base);
Child.prototype.run = function() { return this.base(); };
"#;
    let expected = r#"
class Base {
    base() { return true; }
}
const Child = function() {};
runtime.attachBase(Child, Base);
Child.prototype.run = function() { return this.base(); };
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn function_expression_class_preserves_interleaved_prototype_replacement() {
    let input = r#"
const Child = function() { this.x = 1; };
Child.prototype = makeProto();
Child.prototype.run = function() { return this.x; };
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn function_declaration_preserves_interleaved_prototype_replacement() {
    let input = r#"
function Child() { this.x = 1; }
Child.prototype = makeProto();
Child.prototype.run = function() { return this.x; };
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn function_declaration_preserves_trailing_prototype_replacement() {
    // A replacement after the collected methods discards them from the
    // original object graph; a recovered class would keep them instead.
    let input = r#"
function Child() { this.x = 1; }
Child.prototype.run = function() { return this.x; };
Child.prototype = makeProto();
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn function_declaration_preserves_pre_reference_prototype_replacement() {
    let input = r#"
Child.prototype = makeProto();
function Child() { this.x = 1; }
Child.prototype.run = function() { return this.x; };
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn function_declaration_preserves_prototype_replacement_inside_later_closure() {
    let input = r#"
function Child() { this.x = 1; }
Child.prototype.run = function() { return this.x; };
registerResetHook(function() {
    Child.prototype = makeProto();
});
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn function_declaration_preserves_prototype_replacement_inside_earlier_closure() {
    // Hoisted function declarations tolerate most pre-references, but a
    // closure that replaces the prototype can run after the methods attach.
    let input = r#"
registerResetHook(function() {
    Child.prototype = makeProto();
});
function Child() { this.x = 1; }
Child.prototype.run = function() { return this.x; };
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn function_expression_class_preserves_prototype_replacement_inside_recovered_method() {
    let input = r#"
const Child = function() { this.x = 1; };
Child.prototype.reset = function() {
    Child.prototype = makeProto();
};
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn function_declaration_keeps_recovery_across_define_property_call() {
    let input = r#"
function RecordType() {}
Object.defineProperty(RecordType.prototype, "value", {
    get: makeGetter()
});
RecordType.prototype.serialize = function() { return this.value; };
"#;
    let expected = r#"
class RecordType {
    serialize() { return this.value; }
}
Object.defineProperty(RecordType.prototype, "value", {
    get: makeGetter()
});
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn function_declaration_keeps_recovery_across_define_properties_call() {
    let input = r#"
function TreeNode() {}
Object.defineProperties(TreeNode.prototype, {
    owner: {
        get: function() { return this; }
    }
});
TreeNode.prototype.serialize = function() { return this.owner; };
"#;
    let expected = r#"
class TreeNode {
    serialize() { return this.owner; }
}
Object.defineProperties(TreeNode.prototype, {
    owner: {
        get: function() { return this; }
    }
});
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

// ============================================================
// No-op: function without prototype methods
// ============================================================

#[test]
fn test_noop_no_prototype_methods() {
    let input = r#"
function helper(x) {
    this.x = x;
}
const y = helper(1);
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

// ============================================================
// No-op: regular function (no `this`)
// ============================================================

#[test]
fn test_noop_no_this() {
    let input = r#"
function add(a, b) {
    return a + b;
}
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

// ============================================================
// Multiple classes in same scope
// ============================================================

#[test]
fn test_multiple_classes() {
    let input = r#"
function Foo() { this.x = 1; }
Foo.prototype.getX = function() { return this.x; };
function Bar() { this.y = 2; }
Bar.prototype.getY = function() { return this.y; };
"#;
    let expected = r#"
class Foo {
    constructor() { this.x = 1; }
    getX() { return this.x; }
}
class Bar {
    constructor() { this.y = 2; }
    getY() { return this.y; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

// ============================================================
// Non-function prototype assignment is NOT consumed
// ============================================================

#[test]
fn test_non_function_prototype_left_alone() {
    let input = r#"
function Foo() {}
Foo.prototype.run = function() {};
Foo.prototype.isReactComponent = {};
"#;
    let expected = r#"
class Foo {
    run() {}
}
Foo.prototype.isReactComponent = {};
"#;
    assert_eq_normalized(&apply(input), expected);
}

// ============================================================
// Getter/setter via Object.defineProperty
// ============================================================

#[test]
fn test_getter_setter() {
    let input = r#"
function Foo(val) { this._val = val; }
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function() { return this._val; },
    set: function(v) { this._val = v; }
});
"#;
    let expected = r#"
class Foo {
    constructor(val) { this._val = val; }
    get value() { return this._val; }
    set value(v) { this._val = v; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn define_property_zero_param_setter_gets_dummy_arg() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    set: function() {}
});
"#;
    let expected = r#"
class Foo {
    set value(_) {}
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn define_property_zero_param_setter_recovers_as_class_setter() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function() { return this._value; },
    set: function() {}
});
var foo = new Foo();
use(foo.value);
foo.value = 1;
"#;
    let expected = r#"
class Foo {
    get value() { return this._value; }
    set value(_) {}
}
const foo = new Foo();
use(foo.value);
foo.value = 1;
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn define_property_param_getter_preserves_original_shape() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function(unexpected) { return unexpected; }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn define_property_rest_setter_preserves_original_shape() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    set: function(...values) { use(values); }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn duplicate_getter_params_preserve_define_property_shape() {
    let input = r#"
function Foo(val) { this._val = val; }
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function(a, a) { return this._val; }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn define_property_enumerable_accessor_preserves_original_shape() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "value", {
    enumerable: true,
    configurable: true,
    set: function() {}
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn define_property_nonconfigurable_accessor_preserves_original_shape() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    set: function() {}
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn test_define_property_value_function_method() {
    let input = r#"
function Foo(val) { this._val = val; }
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    writable: true,
    value: function value() { return this._val; }
});
"#;
    let expected = r#"
class Foo {
    constructor(val) { this._val = val; }
    value() { return this._val; }
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn duplicate_value_method_params_preserve_define_property_shape() {
    let input = r#"
function Foo(val) { this._val = val; }
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    writable: true,
    value: function value(a, a) { return a; }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn test_define_property_value_function_enumerable_true_not_method() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "value", {
    enumerable: true,
    configurable: true,
    writable: true,
    value: function value() { return 1; }
});
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

// ============================================================
// Pre-reference relocation (contiguous prelude only)
// ============================================================

#[test]
fn default_export_before_hoisted_constructor_preserves_runtime_order() {
    let input = r#"
export default Legacy;
function Legacy(value) {
    this.value = value;
}
Legacy.prototype.read = function() {
    return this.value;
};
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn named_export_before_hoisted_constructor_still_recovers_class() {
    let input = r#"
export { Legacy as default };
function Legacy(value) {
    this.value = value;
}
Legacy.prototype.read = function() {
    return this.value;
};
"#;
    let expected = r#"
export { Legacy as default };
class Legacy {
    constructor(value) {
        this.value = value;
    }
    read() {
        return this.value;
    }
}
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn export_var_init_before_hoisted_constructor_preserves_runtime_order() {
    let input = r#"
export const cached = Legacy;
function Legacy(value) {
    this.value = value;
}
Legacy.prototype.read = function() {
    return this.value;
};
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

#[test]
fn deferred_export_closure_reference_still_recovers_class() {
    let input = r#"
export const make = (value)=>new Legacy(value);
function Legacy(value) {
    this.value = value;
}
Legacy.prototype.read = function() {
    return this.value;
};
"#;
    let expected = r#"
export const make = (value)=>new Legacy(value);
class Legacy {
    constructor(value) {
        this.value = value;
    }
    read() {
        return this.value;
    }
}
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn test_pre_ref_module_exports() {
    let input = r#"
module.exports = Foo;
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
class Foo {
    constructor(x) { this.x = x; }
    getX() { return this.x; }
}
module.exports = Foo;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn test_pre_ref_esbuild_commonjs_param() {
    let input = r#"
fn4.exports = Foo;
Foo.className = "SyntheticType";
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
class Foo {
    constructor(x) { this.x = x; }
    getX() { return this.x; }
}
fn4.exports = Foo;
Foo.className = "SyntheticType";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn test_pre_ref_exports_default() {
    let input = r#"
exports.default = Foo;
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
class Foo {
    constructor(x) { this.x = x; }
    getX() { return this.x; }
}
exports.default = Foo;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn test_pre_ref_with_gap() {
    // Real esbuild pattern: export + className at top, const/let in between,
    // fn decl much later. Safe patterns are relocated regardless of distance.
    let input = r#"
fn4.exports = Foo;
Foo.className = "SyntheticType";
const x = 1;
const y = 2;
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
const x = 1;
const y = 2;
class Foo {
    constructor(x) { this.x = x; }
    getX() { return this.x; }
}
fn4.exports = Foo;
Foo.className = "SyntheticType";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn test_pre_ref_export_with_gap() {
    let input = r#"
module.exports = Foo;
sideEffect();
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
sideEffect();
class Foo {
    constructor(x) { this.x = x; }
    getX() { return this.x; }
}
module.exports = Foo;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn test_pre_ref_arbitrary_call_skips() {
    let input = r#"
use(Foo);
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn test_pre_ref_call_in_lhs_skips() {
    let input = r#"
getTarget().value = Foo;
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn test_pre_ref_bare_ident_assignment_skips() {
    let input = r#"
x = Foo;
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

#[test]
fn test_pre_ref_mixed_safe_and_unsafe_skips() {
    let input = r#"
module.exports = Foo;
console.log(Foo);
function Foo(x) { this.x = x; }
Foo.prototype.getX = function() { return this.x; };
"#;
    let output = apply(input);
    assert_eq_normalized(&output, input);
}

// ============================================================
// Chained inheritance (protobuf.js codegen pattern)
// ============================================================

#[test]
fn test_chained_inheritance_with_classname() {
    let input = r#"
mod1.exports = Foo;
((Foo.prototype = Object.create(Bar.prototype)).constructor = Foo).className = "Root";
function Foo(x) {
    Bar.call(this, x);
}
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
class Foo extends Bar {
    constructor(x) {
        super(x);
    }
    getX() { return this.x; }
}
mod1.exports = Foo;
Foo.className = "Root";
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn test_chained_inheritance_without_classname() {
    let input = r#"
mod1.exports = Foo;
(Foo.prototype = Object.create(Bar.prototype)).constructor = Foo;
function Foo(x) {
    Bar.call(this, x);
}
Foo.prototype.getX = function() { return this.x; };
"#;
    let expected = r#"
class Foo extends Bar {
    constructor(x) {
        super(x);
    }
    getX() { return this.x; }
}
mod1.exports = Foo;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn hoisted_constructor_preserves_unrecognized_interleaved_inheritance() {
    // Terser moves the hoisted constructor before TypeScript's helper call.
    // A native class has a non-writable prototype, so leaving this call after
    // class recovery can throw instead of establishing the inheritance chain.
    for setup in [
        "__extends(Child, Parent);",
        "ts.__extends(Child, Parent);",
        "runtime.attachBase(Child, Parent);",
    ] {
        let input = format!(
            r#"
function Child() {{ return Parent.apply(this, arguments) || this; }}
{setup}
Child.prototype.run = function() {{ return this.value; }};
"#
        );
        assert_eq_normalized(&apply_resolved(&input), &input);
    }
}

#[test]
fn alias_prototype_replacement_preserves_function_constructor() {
    // Babel loose inheritance can route the whole-prototype replacement
    // through a constructor alias. If the surrounding class-IIFE recognizer
    // cannot consume the complete setup, this fallback must stay callable.
    let input = r#"
function Child() { return Base.apply(this, arguments) || this; }
var constructorAlias, baseAlias;
baseAlias = Base;
constructorAlias = Child;
constructorAlias.prototype = Object.create(baseAlias.prototype);
constructorAlias.prototype.constructor = constructorAlias;
runtimeLink(constructorAlias, baseAlias);
Child.prototype.run = function() { return this.value; };
"#;
    assert_eq_normalized(&apply_resolved(input), input);
}

// ============================================================
// Named function expressions: the inner name binding
// ============================================================

#[test]
fn self_referencing_named_method_expression_stays_on_the_prototype() {
    // protobufjs shape: the method passes itself to a helper by its own
    // function-expression name. A class method has no such binding, so
    // converting it would leave `q` undeclared.
    let input = r#"
function Service(rpcImpl) {
    this.rpcImpl = rpcImpl;
}
Service.prototype.rpcCall = function q(method, req, callback) {
    var self = this;
    if (!callback) return util.asPromise(q, self, method, req);
    return self.rpcImpl(method, req, callback);
};
Service.prototype.end = function() {
    this.rpcImpl = null;
    return this;
};
"#;
    let expected = r#"
class Service {
    constructor(rpcImpl){
        this.rpcImpl = rpcImpl;
    }
    end() {
        this.rpcImpl = null;
        return this;
    }
}
Service.prototype.rpcCall = function q(method, req, callback) {
    var self = this;
    if (!callback) return util.asPromise(q, self, method, req);
    return self.rpcImpl(method, req, callback);
};
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn unreferenced_named_method_expression_converts_and_drops_the_name() {
    let input = r#"
function Foo() {}
Foo.prototype.run = function run() { return 1; };
Foo.create = function create() { return new Foo(); };
"#;
    let expected = r#"
class Foo {
    run() { return 1; }
    static create() { return new Foo(); }
}
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn self_referencing_named_descriptor_value_stays_on_the_prototype() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "again", {
    value: function q() { return q; },
    writable: true,
    configurable: true
});
Foo.prototype.run = function() { return 1; };
"#;
    let expected = r#"
class Foo {
    run() { return 1; }
}
Object.defineProperty(Foo.prototype, "again", {
    value: function q() { return q; },
    writable: true,
    configurable: true
});
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn self_referencing_named_accessor_callback_stays_on_the_prototype() {
    let input = r#"
function Foo() {}
Object.defineProperty(Foo.prototype, "self", {
    get: function q() { return q; },
    configurable: true
});
Foo.prototype.run = function() { return 1; };
"#;
    let expected = r#"
class Foo {
    run() { return 1; }
}
Object.defineProperty(Foo.prototype, "self", {
    get: function q() { return q; },
    configurable: true
});
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

/// Decorator factory whose value is `Decorator(...) || Fallback`, with the
/// subclass call nested in an argument rather than `var Child = IIFE`.
/// `var Child = IIFE` is recovered to `extends` and would consume the `.call`.
///
/// Reproduce the producer with Babel 7 then Terser (no extra config file):
/// `@babel/core@7.26.10`, `@babel/plugin-proposal-decorators@7.25.9`
/// (`{ legacy: true }`), `@babel/plugin-transform-class-properties@7.25.9`
/// (`{ loose: true }`), `@babel/plugin-transform-classes@7.25.9`
/// (`{ loose: true }`), then `terser@5.36.0` with `compress.passes = 2` and
/// `mangle: false`. Plugin order is decorators, class properties, classes.
/// Terser turns the loose `_proto.method =` temp into
/// `Entry.prototype.takeEffect = …` inside `return …, Entry`, and the
/// subclass stays `function (_Entry2) { _Entry2.call(this, ...args) }(Entry)`.
/// That is the input this helper shrinks.
fn decorator_factory_with_subclass(subclass_body: &str, comma_return: bool) -> String {
    let factory_body = if comma_return {
        r#"
        function e() {
            this.flag = true;
        }
        return e.prototype.run = function () {}, e;
        "#
    } else {
        r#"
        function e() {
            this.flag = true;
        }
        e.prototype.run = function () {};
        return e;
        "#
    };
    format!(
        r#"
var Field = {{}};
var Desc = {{ initializer: function () {{ return true; }} }};
var Ctor;
var Fallback;
var slot;
var Decorated;
var Child;
Decorated = Decorator((slot = applyDecoratedDescriptor((Ctor = function () {{
    {factory_body}
}}()).prototype, "flag", [Field], Desc), Fallback = Ctor)) || Fallback;
Child = function (e) {{
    {subclass_body}
}}(Decorated);
"#
    )
}

#[test]
fn decorator_factory_call_keeps_inner_constructor_as_function() {
    let input = decorator_factory_with_subclass(
        r#"
        function t() {
            return e.call(this) || this;
        }
        inheritsLoose(t, e);
        return t;
        "#,
        false,
    );
    let output = apply_resolved(&input);
    assert!(
        !output.contains("class e"),
        "a same-file .call through || must keep the factory constructor callable:\n{output}"
    );
    assert!(
        output.contains("e.call(this)"),
        "the subclass must keep the function .call:\n{output}"
    );
    assert!(
        !output.contains("super("),
        "this shape must not invent super():\n{output}"
    );
}

#[test]
fn decorator_factory_behind_exports_chain_keeps_constructor_callable() {
    // shape: producer @babel/core@7.28.5 with plugin-proposal-decorators@7.28.0
    // (legacy), plugin-transform-class-properties@7.28.6 (loose),
    // plugin-transform-classes@7.28.6 (loose), and
    // plugin-transform-modules-commonjs@7.28.6, then terser@5.51.2 defaults.
    // At minimal the CommonJS export stays an assignment chain, so the
    // decorator value reaches the binding through `exports.Decorated = …`.
    let input = r#"
var Field = {};
var Desc = { initializer: function () { return true; } };
var Ctor;
var Fallback;
var slot;
var Decorated = exports.Decorated = Decorator((slot = applyDecoratedDescriptor((Ctor = function () {
    function e() {
        this.flag = true;
    }
    e.prototype.run = function () {};
    return e;
}()).prototype, "flag", [Field], Desc), Fallback = Ctor)) || Fallback;
var Child = exports.Child = Decorator(function (e) {
    function t() {
        return e.call(this) || this;
    }
    inheritsLoose(t, e);
    return t;
}(Decorated));
"#;
    let output = apply_resolved(input);
    assert!(
        !output.contains("class e"),
        "a same-file .call through an exports chain must keep the constructor callable:\n{output}"
    );
    assert!(output.contains("e.call(this)"), "{output}");
}

#[test]
fn decorator_factory_call_apply_keeps_constructor_in_pipeline() {
    let input = decorator_factory_with_subclass(
        r#"
        function t() {
            var n = e.call.apply(e, [this].concat(arguments)) || this;
            return n;
        }
        inheritsLoose(t, e);
        return t;
        "#,
        true,
    );
    let output = common::render_pipeline(&input);
    assert!(
        !output.contains("class e"),
        "pipeline must not class-ify a constructor still reached by .call:\n{output}"
    );
    assert!(
        output.contains(".call("),
        "the leftover call must remain after concat spread:\n{output}"
    );
    assert!(!output.contains("super("), "{output}");
}

#[test]
fn decorator_factory_inherits_loose_without_call_still_recovers() {
    let input = decorator_factory_with_subclass(
        r#"
        function t() {}
        inheritsLoose(t, e);
        return t;
        "#,
        false,
    );
    let output = apply_resolved(&input);
    assert!(
        output.contains("class e"),
        "inheritsLoose alone must not pin the factory constructor:\n{output}"
    );
}

#[test]
fn comma_value_alias_uses_only_the_last_item() {
    let head_called = r#"
function Ctor() { this.flag = true; }
Ctor.prototype.run = function () { return this.flag; };
function other() { this.flag = false; }
other.prototype.read = function () { return this.flag; };
var x = (Ctor, other);
function make() { return x.call(this); }
"#;
    let output = apply_resolved(head_called);
    assert!(output.contains("class Ctor"), "{output}");
    assert!(!output.contains("class other"), "{output}");
    assert!(output.contains("x.call(this)"), "{output}");

    let tail_called = r#"
function Ctor() { this.flag = true; }
Ctor.prototype.run = function () { return this.flag; };
function other() { this.flag = false; }
other.prototype.read = function () { return this.flag; };
var x = (other, Ctor);
function make() { return x.call(this); }
"#;
    let output = apply_resolved(tail_called);
    assert!(output.contains("class other"), "{output}");
    assert!(!output.contains("class Ctor"), "{output}");
    assert!(output.contains("x.call(this)"), "{output}");
}

#[test]
fn helper_call_does_not_pin_parent_constructor() {
    // `.call` on the helper result must not reach the helper's argument.
    // Entering the call would pin Parent and this assertion would fail.
    let input = r#"
function Parent() { this.flag = true; }
Parent.prototype.run = function () { return this.flag; };
var t = helper(Parent);
function make() { return t.call(this, 1); }
"#;
    let output = apply_resolved(input);
    assert!(
        output.contains("class Parent"),
        "a helper's .call must not keep Parent as a function:\n{output}"
    );
    assert!(output.contains("t.call(this, 1)"), "{output}");
}

#[test]
fn shadowed_parameter_call_does_not_pin_decorator_factory() {
    let input = r#"
var Field = {};
var Desc = { initializer: function () { return true; } };
var Ctor;
var Fallback;
var slot;
var Decorated;
Decorated = Decorator((slot = applyDecoratedDescriptor((Ctor = function () {
    function e() {
        this.flag = true;
    }
    e.prototype.run = function () {};
    return e;
}()).prototype, "flag", [Field], Desc), Fallback = Ctor)) || Fallback;
function make(e) {
    return e.call(this);
}
make(Unrelated);
"#;
    let output = apply_resolved(input);
    assert!(
        output.contains("class e"),
        "a same short name in another parameter must not pin the factory:\n{output}"
    );
    assert!(output.contains("e.call(this)"), "{output}");
}

#[test]
fn assigned_iife_result_keeps_returned_constructor_callable() {
    let input = r#"
var Constructor;
Constructor = function() {
    function Inner(value) { this.value = value; }
    Inner.prototype.read = function() { return this.value; };
    return Inner;
}();
(function(ctor) { return ctor.apply({}, [3]); })(Constructor);
"#;
    assert_eq_normalized(&apply_resolved(input), input);
    let output = common::render_pipeline(input);
    assert!(!output.contains("class Inner"), "{output}");
}

// ============================================================
// A member the module constructs keeps its function assignment
// ============================================================

#[test]
fn constructed_static_member_stays_assignment() {
    // shape: hypothetical (a constructor hung on another constructor)
    let input = r#"
function Shape(name) { this.name = name; }
Shape.prototype.describe = function() { return this.name; };
Shape.Point = function(x) { this.x = x; };
Shape.create = function(name) { return new Shape(name); };
export function make() { return new Shape.Point(1); }
"#;
    let expected = r#"
class Shape {
    constructor(name) { this.name = name; }
    describe() { return this.name; }
    static create(name) { return new Shape(name); }
}
Shape.Point = function(x) { this.x = x; };
export function make() { return new Shape.Point(1); }
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn static_member_with_prototype_writes_stays_assignment() {
    // shape: producer spark-md5@3.0.2 as published (`SparkMD5.ArrayBuffer`)
    let input = r#"
function Hasher() { this.reset(); }
Hasher.prototype.reset = function() { this.n = 0; };
Hasher.Buffer = function() { this.reset(); };
Hasher.Buffer.prototype.reset = function() { this.n = 1; };
"#;
    let expected = r#"
class Hasher {
    constructor() { this.reset(); }
    reset() { this.n = 0; }
}
Hasher.Buffer = function() { this.reset(); };
Hasher.Buffer.prototype.reset = function() { this.n = 1; };
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn constructed_static_member_through_alias_stays_assignment() {
    let input = r#"
function Shape() {}
Shape.prototype.area = function() { return 0; };
Shape.Point = function() { this.x = 1; };
var S = Shape;
export function make() { return new S.Point(); }
"#;
    let expected = r#"
class Shape {
    area() { return 0; }
}
Shape.Point = function() { this.x = 1; };
var S = Shape;
export function make() { return new S.Point(); }
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn constructed_prototype_member_stays_assignment() {
    let input = r#"
function Shape() {}
Shape.prototype.area = function() { return 0; };
Shape.prototype.Part = function() { this.p = 1; };
export function make() { return new Shape.prototype.Part(); }
"#;
    let expected = r#"
class Shape {
    area() { return 0; }
}
Shape.prototype.Part = function() { this.p = 1; };
export function make() { return new Shape.prototype.Part(); }
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn instanceof_static_member_stays_assignment() {
    let input = r#"
function Shape() {}
Shape.prototype.area = function() { return 0; };
Shape.Point = function() {};
export function isPoint(v) { return v instanceof Shape.Point; }
"#;
    let expected = r#"
class Shape {
    area() { return 0; }
}
Shape.Point = function() {};
export function isPoint(v) { return v instanceof Shape.Point; }
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn called_static_member_still_becomes_static_method() {
    let input = r#"
function Shape() {}
Shape.prototype.area = function() { return 0; };
Shape.create = function() { return new Shape(); };
export function make() { return Shape.create(); }
"#;
    let expected = r#"
class Shape {
    area() { return 0; }
    static create() { return new Shape(); }
}
export function make() { return Shape.create(); }
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn construction_through_shadowing_binding_does_not_keep_member() {
    let input = r#"
function Shape() {}
Shape.prototype.area = function() { return 0; };
Shape.Point = function() {};
export function make(Shape) { return new Shape.Point(); }
"#;
    let expected = r#"
class Shape {
    area() { return 0; }
    static Point() {}
}
export function make(Shape) { return new Shape.Point(); }
"#;
    assert_eq_normalized(&apply_resolved(input), expected);
}

#[test]
fn pipeline_keeps_constructed_static_member_constructible() {
    // shape: producer spark-md5@3.0.2 as published, reduced
    let input = r#"
(function (factory) {
    module.exports = factory();
})(function () {
    function Hasher() { this.reset(); }
    Hasher.prototype.reset = function () { this.n = 0; return this; };
    Hasher.hash = function (s) { return new Hasher().reset().n + s.length; };
    Hasher.Buffer = function () { this.reset(); };
    Hasher.Buffer.prototype.reset = function () { this.n = 1; return this; };
    return Hasher;
});
"#;
    let output = render(input);
    assert!(output.contains("class Hasher"), "{output}");
    assert!(output.contains("static hash("), "{output}");
    assert!(output.contains("Hasher.Buffer = function"), "{output}");
    assert!(!output.contains("static Buffer"), "{output}");
}

// ============================================================
// Enumeration: class methods are not enumerable
// (docs/rewrite-assumptions.md, `prototype_methods_not_enumerated`)
// ============================================================

#[test]
fn a_prototype_the_scope_enumerates_keeps_its_methods_assigned() {
    // shape: hypothetical, the component-emitter mixin form
    for enumeration in [
        "for (var key in Emitter.prototype) target[key] = Emitter.prototype[key];",
        "mixin(target, Emitter.prototype);",
        "Object.assign(target, Emitter.prototype);",
        "var proto = Emitter.prototype; mixin(target, proto);",
        "var proto = Emitter.prototype; for (var key in proto) list.push(key);",
        "for (var key in new Emitter()) list.push(key);",
        "var emitter = new Emitter(); for (var key in emitter) list.push(key);",
        "Object.keys(Emitter).forEach(log);",
    ] {
        let input = format!(
            "function Emitter() {{ this.handlers = {{}}; }}\n\
             Emitter.prototype.on = function (name) {{ this.handlers[name] = true; }};\n\
             Emitter.create = function () {{ return new Emitter(); }};\n\
             {enumeration}"
        );
        let output = apply_resolved(&input);
        assert!(
            output.contains("Emitter.prototype.on = function"),
            "{enumeration}\n{output}"
        );
        assert!(!output.contains("class Emitter"), "{enumeration}\n{output}");
    }
}

#[test]
fn a_method_that_enumerates_this_keeps_the_constructor_a_function() {
    // shape: hypothetical, a hand-written ES5 toJSON over every key
    let input = r#"
function Model(data) { this.data = data; }
Model.prototype.toJSON = function () {
    var out = {};
    for (var key in this) out[key] = this[key];
    return out;
};
"#;
    let output = apply_resolved(input);
    assert!(
        output.contains("Model.prototype.toJSON = function"),
        "{output}"
    );
}

#[test]
fn inheritance_and_member_reads_of_the_prototype_still_recover_a_class() {
    // shape: hypothetical, ES5 inheritance without enumeration
    let input = r#"
function Base() { this.ready = true; }
Base.prototype.start = function () { return this.ready; };
function Child() { Base.call(this); }
Child.prototype = Object.create(Base.prototype);
Child.prototype.constructor = Child;
Child.prototype.run = function () { return Base.prototype.start.call(this); };
Object.defineProperty(Child.prototype, "name", { get: function () { return "child"; }, configurable: true });
Object.assign(Child, { kind: "child" });
var arrow = function () { for (var key in this) log(key); };
"#;
    let output = apply_resolved(input);
    assert!(output.contains("class Base"), "{output}");
    assert!(output.contains("class Child extends Base"), "{output}");
}

#[test]
fn minimal_keeps_prototype_assignments() {
    let input = r#"
function Point(x) { this.x = x; }
Point.prototype.read = function () { return this.x; };
export default Point;
"#;
    let minimal = common::render_with_level(input, wakaru_core::rules::RewriteLevel::Minimal);
    assert!(
        minimal.contains("Point.prototype.read = function"),
        "{minimal}"
    );
    let standard = render(input);
    assert!(standard.contains("class Point"), "{standard}");
}

#[test]
fn comparing_with_the_prototype_still_recovers_a_class() {
    // shape: hypothetical, a receiver check against the prototype
    let input = r#"
function Widget() { this.ready = true; }
Widget.prototype.receiver = function () { return this === Widget.prototype ? "prototype" : "other"; };
"#;
    let output = apply_resolved(input);
    assert!(output.contains("class Widget"), "{output}");
}

#[test]
fn members_written_through_a_prototype_variable_still_recover_a_class() {
    // shape: hypothetical, the long.js `var LongPrototype = Long.prototype` form
    let input = r#"
function Long(low, high) { this.low = low; this.high = high; }
Long.fromBits = function (low, high) { return new Long(low, high); };
Long.prototype.isZero = function () { return this.low === 0; };
var LongPrototype = Long.prototype;
LongPrototype.toInt = function () { return this.low; };
"#;
    let output = apply_resolved(input);
    assert!(output.contains("class Long"), "{output}");
    assert!(
        output.contains("LongPrototype.toInt = function"),
        "{output}"
    );
}

#[test]
fn assigning_into_the_prototype_still_recovers_a_class() {
    // shape: hypothetical, `Object.assign(F.prototype, {…})` adds members
    let input = r#"
function Store() { this.items = []; }
Store.prototype.add = function (item) { this.items.push(item); };
Object.assign(Store.prototype, { size: function () { return this.items.length; } });
"#;
    let output = apply_resolved(input);
    assert!(output.contains("class Store"), "{output}");
}

#[test]
fn reading_an_accessor_descriptor_still_recovers_a_class() {
    // shape: hypothetical, a reflection check on a native-attribute accessor
    let input = r#"
function Widget() {}
Object.defineProperty(Widget.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function () { return this._value; },
    set: function () {}
});
var descriptor = Object.getOwnPropertyDescriptor(Widget.prototype, "value");
use(descriptor.enumerable, descriptor.configurable);
"#;
    let output = apply_resolved(input);
    assert!(output.contains("class Widget"), "{output}");
    assert!(output.contains("get value()"), "{output}");
}

#[test]
fn reading_the_descriptor_of_an_assigned_method_keeps_the_constructor_a_function() {
    // shape: hypothetical; the class method would turn non-enumerable
    for read in [
        r#"Object.getOwnPropertyDescriptor(Widget.prototype, "render")"#,
        r#"Object.getOwnPropertyDescriptor(Widget.prototype, key)"#,
        r#"(Widget.prototype[name] = null, Object.getOwnPropertyDescriptor(Widget.prototype, "other"))"#,
    ] {
        let input = format!(
            "function Widget() {{}}\n\
             Widget.prototype.render = function () {{ return 1; }};\n\
             use({read});"
        );
        let output = apply_resolved(&input);
        assert!(!output.contains("class Widget"), "{read}\n{output}");
    }
}

#[test]
fn var_read_by_a_constructor_that_becomes_a_class_gets_const_in_the_same_run() {
    // VarDeclToLetConst runs first and keeps `defaults` a `var`: the hoisted
    // `function View` before it reads it. Once View is a class, which is not
    // hoisted, the same run decides `defaults` again.
    let input = r#"
(function ($) {
  function View(config) { var options = $.extend({}, defaults, config); this.options = options; }
  View.prototype.init = function () { return this.options.delay; };
  var defaults = { delay: 200 };
  $.view = function (c) { return new View(c); };
})(jQuery);
"#;
    let expected = r#"
(function(jQuery_1) {
  class View {
    constructor(config) {
      const options = jQuery_1.extend({}, defaults, config);
      this.options = options;
    }
    init() {
      return this.options.delay;
    }
  }
  const defaults = {
    delay: 200
  };
  jQuery_1.view = function(c) {
    return new View(c);
  };
})(jQuery);
"#;
    assert_eq_normalized(&render(input), expected);
}

#[test]
fn a_hoisted_constructor_that_stays_a_function_keeps_the_var() {
    // No class conversion (the constructor has no prototype members), so
    // nothing changes for `defaults`.
    let input = r#"
(function ($) {
  function make(config) { return $.extend({}, defaults, config); }
  var defaults = { delay: 200 };
  $.make = make;
})(jQuery);
"#;
    let output = render(input);
    assert!(output.contains("var defaults"), "{output}");
}

fn apply_with_mark(input: &str) -> String {
    render_rule(input, |mark| {
        UnPrototypeClass::default().with_unresolved_mark(mark)
    })
}

#[test]
fn global_object_define_property_becomes_an_accessor() {
    let input = r#"
function Foo(val) { this._val = val; }
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function() { return this._val; }
});
"#;
    let expected = r#"
class Foo {
    constructor(val) { this._val = val; }
    get value() { return this._val; }
}
"#;
    assert_eq_normalized(&apply_with_mark(input), expected);
}

#[test]
fn local_object_define_property_is_not_an_accessor() {
    // `Object` is an import, so its `defineProperty` can do anything.
    let input = r#"
import { Object } from "lib";
function Foo(val) { this._val = val; }
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function() { return this._val; }
});
"#;
    assert_eq_normalized(&apply_with_mark(input), input);
}

#[test]
fn local_object_create_is_not_inheritance() {
    let input = r#"
function make(Object, Parent) {
    function Child(name) {
        Parent.call(this, name);
    }
    Child.prototype = Object.create(Parent.prototype);
    Child.prototype.speak = function() { return "hi"; };
    return Child;
}
"#;
    let output = apply_with_mark(input);
    assert!(!output.contains("extends"), "{output}");
}

#[test]
fn global_object_create_is_inheritance() {
    let input = r#"
function make(Parent) {
    function Child(name) {
        Parent.call(this, name);
    }
    Child.prototype = Object.create(Parent.prototype);
    Child.prototype.speak = function() { return "hi"; };
    return Child;
}
"#;
    let output = apply_with_mark(input);
    assert!(output.contains("class Child extends Parent"), "{output}");
}

#[test]
fn pipeline_keeps_define_property_on_an_imported_object() {
    // The registry entry must hand the rule its unresolved mark; without it
    // the rule falls back to matching `Object` by name.
    let input = r#"
import { Object } from "lib";
function Foo(val) { this._val = val; }
Foo.prototype.read = function() { return this._val; };
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function() { return this._val; }
});
export { Foo };
"#;
    let output = render(input);
    assert!(
        output.contains("Object.defineProperty(Foo.prototype"),
        "{output}"
    );
    assert!(!output.contains("get value()"), "{output}");
}

#[test]
fn pipeline_turns_define_property_on_the_global_object_into_an_accessor() {
    let input = r#"
function Foo(val) { this._val = val; }
Foo.prototype.read = function() { return this._val; };
Object.defineProperty(Foo.prototype, "value", {
    enumerable: false,
    configurable: true,
    get: function() { return this._val; }
});
export { Foo };
"#;
    let output = render(input);
    assert!(output.contains("get value()"), "{output}");
}

/// A body that answers a call without `new` by constructing itself is
/// written to be called; a class would throw before the guard runs.
#[test]
fn constructor_that_works_without_new_stays_function() {
    for input in [
        r#"
function Token(v) { if (!(this instanceof Token)) return new Token(v); this.v = v; }
Token.prototype.get = function () { return this.v; };
"#,
        r#"
function Token(v) { if (!(this instanceof Token)) { return new Token(v); } this.v = v; }
Token.prototype.get = function () { return this.v; };
"#,
        r#"
function Token(v) { return v instanceof Token ? v : this instanceof Token ? void (this.v = v) : new Token(v); }
Token.prototype.get = function () { return this.v; };
"#,
        r#"
var Token = function (v) { if (!(this instanceof Token)) return new Token(v); this.v = v; };
Token.prototype.get = function () { return this.v; };
"#,
    ] {
        assert_eq_normalized(&apply(input), input);
    }
}

#[test]
fn constructor_that_builds_another_of_its_kind_still_recovers() {
    // The compiled class check throws, and the `new` is not its answer to a
    // call.
    let input = r#"
function Tree(depth) {
    if (!(this instanceof Tree)) throw new TypeError("Cannot call a class as a function");
    if (depth) this.left = new Tree(depth - 1);
}
Tree.prototype.clone = function () { return this instanceof Tree ? new Tree(0) : null; };
"#;
    assert!(apply(input).contains("class Tree"), "{}", apply(input));
}

/// `this.constructor$(v)` runs the parent on the instance, as
/// `Parent.call(this, v)` does.
#[test]
fn parent_stored_on_the_instance_and_called_there_stays_function() {
    for store in [
        "Child.prototype.constructor$ = Parent;",
        "function inherits(C, P) { function T() { this.constructor = C; this.constructor$ = P; } T.prototype = P.prototype; C.prototype = new T(); } inherits(Child, Parent);",
    ] {
        let input = format!(
            "function Parent(v) {{ this.v = v; }}
Parent.prototype.get = function () {{ return this.v; }};
function Child(v) {{ this.constructor$(v); }}
{store}
Child.prototype.two = function () {{ return 2; }};"
        );
        let output = apply(&input);
        assert!(!output.contains("class Parent"), "{output}");
    }
}

#[test]
fn stored_constructor_only_constructed_still_recovers() {
    let input = r#"
function Item(v) { this.v = v; }
Item.prototype.get = function () { return this.v; };
function List() { this.Item = Item; }
List.prototype.make = function (v) { return new this.Item(v); };
"#;
    let output = apply(input);
    assert!(output.contains("class Item"), "{output}");
    assert!(output.contains("class List"), "{output}");
}
