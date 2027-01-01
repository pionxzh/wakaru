use crate::common::{assert_eq_normalized, render_rule};
use wakaru_core::rules::UnWebpackObjectGetters;

fn apply(input: &str) -> String {
    render_rule(input, UnWebpackObjectGetters::new)
}

#[test]
fn folds_define_properties_into_object_literal_getters() {
    let input = r#"
export const utils = {};
Object.defineProperties(utils, {
  TASK: {
    enumerable: true,
    get: ()=>o.e
  },
  SAGA_ACTION: {
    enumerable: true,
    get: ()=>o.c
  }
});
"#;
    let expected = r#"
export const utils = {
  get TASK() {
    return o.e;
  },
  get SAGA_ACTION() {
    return o.c;
  }
};
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn keeps_the_es_module_marker_that_other_code_reads() {
    let input = r#"
const layout = {};
require.r(layout);
require.d(layout, { grid: ()=>grid });
const grid = 1;
if (layout.__esModule) {
  Object.defineProperty(target, "__esModule", { value: true });
}
"#;
    let expected = r#"
const layout = {
  get grid() {
    return grid;
  }
};
Object.defineProperty(layout, "__esModule", { value: true });
const grid = 1;
if (layout.__esModule) {
  Object.defineProperty(target, "__esModule", { value: true });
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn keeps_the_marker_in_a_function_body_and_drops_one_read_on_another_object() {
    let input = r#"
function start() {
  const layout = {};
  require.r(layout);
  require.d(layout, { grid: ()=>grid });
  return ()=>layout["__esModule"];
}
const theme = {};
require.r(theme);
require.d(theme, { color: ()=>color });
use(other.__esModule, theme.color);
"#;
    let expected = r#"
function start() {
  const layout = {
    get grid() {
      return grid;
    }
  };
  Object.defineProperty(layout, "__esModule", { value: true });
  return ()=>layout["__esModule"];
}
const theme = {
  get color() {
    return color;
  }
};
use(other.__esModule, theme.color);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_non_exact_descriptors() {
    let input = r#"
const utils = {};
Object.defineProperties(utils, {
  TASK: {
    enumerable: true,
    configurable: true,
    get: ()=>o.e
  },
  noop: {
    enumerable: true,
    get: ()=>o.u
  }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_non_getter_define_properties_blocks() {
    let input = r#"
const utils = {};
Object.defineProperties(utils, {
  TASK: {
    enumerable: true,
    value: o.e
  },
  noop: {
    enumerable: true,
    get: ()=>o.u
  }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_named_or_parameterized_getters() {
    let input = r#"
const utils = {};
Object.defineProperties(utils, {
  TASK: {
    enumerable: true,
    get: function taskGetter() {
      return o.e;
    }
  },
  noop: {
    enumerable: true,
    get: (value)=>value
  }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_when_not_immediately_following_empty_object_init() {
    let input = r#"
const utils = {};
sideEffect();
Object.defineProperties(utils, {
  TASK: {
    enumerable: true,
    get: ()=>o.e
  },
  noop: {
    enumerable: true,
    get: ()=>o.u
  }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn folds_webpack_require_d_map_into_object_literal_getters() {
    let input = r#"
const integrations = {};
require.r(integrations);
require.d(integrations, {
  FunctionToString() {
    return FunctionToString;
  },
  InboundFilters() {
    return InboundFilters;
  }
});
class FunctionToString {}
class InboundFilters {}
"#;
    let expected = r#"
const integrations = {
  get FunctionToString() {
    return FunctionToString;
  },
  get InboundFilters() {
    return InboundFilters;
  }
};
class FunctionToString {}
class InboundFilters {}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn folds_webpack_require_d_map_after_unrelated_declaration() {
    let input = r#"
const integrations = {};
function helper(value) {
  return value;
}
require.r(integrations);
require.d(integrations, {
  Breadcrumbs() {
    return Breadcrumbs;
  },
  Dedupe() {
    return Dedupe;
  }
});
class Breadcrumbs {}
class Dedupe {}
"#;
    let expected = r#"
const integrations = {
  get Breadcrumbs() {
    return Breadcrumbs;
  },
  get Dedupe() {
    return Dedupe;
  }
};
function helper(value) {
  return value;
}
class Breadcrumbs {}
class Dedupe {}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_webpack_require_d_map_when_target_is_used_before_definition() {
    let input = r#"
const integrations = {};
use(integrations);
require.r(integrations);
require.d(integrations, {
  Breadcrumbs() {
    return Breadcrumbs;
  },
  Dedupe() {
    return Dedupe;
  }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn folds_webpack_require_d_map_inside_a_function_body() {
    // shape: producer webpack@5.111.1 mode=production (Terser). The entry's
    // escaping namespace object stays in the startup IIFE.
    let input = r#"
(()=>{
  "use strict";
  var e = require("./module-100.js");
  var r = {};
  require.r(r);
  require.d(r, {
    alpha: ()=>e.first,
    beta: ()=>e.second
  });
  globalThis.sink = r;
})();
"#;
    let expected = r#"
(()=>{
  "use strict";
  var e = require("./module-100.js");
  var r = {
    get alpha() {
      return e.first;
    },
    get beta() {
      return e.second;
    }
  };
  globalThis.sink = r;
})();
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_webpack_require_d_map_inside_a_function_when_target_is_used_first() {
    let input = r#"
function init() {
  var r = {};
  use(r);
  require.r(r);
  require.d(r, {
    alpha: ()=>alpha,
    beta: ()=>beta
  });
  return r;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_webpack_require_d_map_inside_a_function_with_a_local_require() {
    let input = r#"
function init(require) {
  var r = {};
  require.r(r);
  require.d(r, {
    alpha: ()=>alpha,
    beta: ()=>beta
  });
  return r;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn folds_consecutive_define_property_calls_into_getters() {
    let input = r#"
export const ns = {};
Object.defineProperty(ns, "foo", {
  enumerable: true,
  get: ()=>fooValue
});
Object.defineProperty(ns, "bar", {
  enumerable: true,
  get: ()=>barValue
});
"#;
    let expected = r#"
export const ns = {
  get foo() {
    return fooValue;
  },
  get bar() {
    return barValue;
  }
};
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn folds_define_property_with_function_getter() {
    let input = r#"
export const ns = {};
Object.defineProperty(ns, "alpha", {
  enumerable: true,
  get: function() { return alphaValue; }
});
Object.defineProperty(ns, "beta", {
  enumerable: true,
  get: function() { return betaValue; }
});
"#;
    let expected = r#"
export const ns = {
  get alpha() {
    return alphaValue;
  },
  get beta() {
    return betaValue;
  }
};
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_single_define_property_call() {
    let input = r#"
export const ns = {};
Object.defineProperty(ns, "only", {
  enumerable: true,
  get: ()=>onlyValue
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_define_property_without_enumerable() {
    let input = r#"
export const ns = {};
Object.defineProperty(ns, "foo", {
  get: ()=>fooValue
});
Object.defineProperty(ns, "bar", {
  get: ()=>barValue
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_odp_calls_after_intervening_side_effect() {
    let input = r#"
export const ns = {};
sideEffect();
Object.defineProperty(ns, "foo", {
  enumerable: true,
  get: ()=>fooValue
});
Object.defineProperty(ns, "bar", {
  enumerable: true,
  get: ()=>barValue
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn stops_odp_collection_on_intervening_statement() {
    let input = r#"
export const ns = {};
Object.defineProperty(ns, "foo", {
  enumerable: true,
  get: ()=>fooValue
});
Object.defineProperty(ns, "bar", {
  enumerable: true,
  get: ()=>barValue
});
sideEffect();
Object.defineProperty(ns, "baz", {
  enumerable: true,
  get: ()=>bazValue
});
"#;
    let expected = r#"
export const ns = {
  get foo() {
    return fooValue;
  },
  get bar() {
    return barValue;
  }
};
sideEffect();
Object.defineProperty(ns, "baz", {
  enumerable: true,
  get: ()=>bazValue
});
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn folds_define_property_in_block_scope() {
    let input = r#"
function init() {
  const ns = {};
  Object.defineProperty(ns, "a", {
    enumerable: true,
    get: ()=>aValue
  });
  Object.defineProperty(ns, "b", {
    enumerable: true,
    get: ()=>bValue
  });
  return ns;
}
"#;
    let expected = r#"
function init() {
  const ns = {
    get a() {
      return aValue;
    },
    get b() {
      return bValue;
    }
  };
  return ns;
}
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_calls_on_a_shadowed_local_object_binding() {
    // A local binding named `Object` is not the global: its defineProperty
    // may do anything, so deleting the calls and folding getters is unsound.
    let input = r#"
function init(Object) {
  const ns = {};
  Object.defineProperty(ns, "a", {
    enumerable: true,
    get: ()=>aValue
  });
  Object.defineProperty(ns, "b", {
    enumerable: true,
    get: ()=>bValue
  });
  return ns;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn preserves_define_properties_on_a_shadowed_local_object_binding() {
    let input = r#"
function init(Object) {
  const utils = {};
  Object.defineProperties(utils, {
    TASK: {
      enumerable: true,
      get: ()=>o.e
    },
    SAGA_ACTION: {
      enumerable: true,
      get: ()=>o.c
    }
  });
  return utils;
}
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn keeps_define_properties_in_module_with_direct_eval() {
    let input = r#"
eval(s);
const utils = {};
Object.defineProperties(utils, {
  TASK: {
    enumerable: true,
    get: ()=>o.e
  },
  SAGA_ACTION: {
    enumerable: true,
    get: ()=>o.c
  }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn keeps_require_d_map_in_module_with_with_statement() {
    let input = r#"
with (o) {}
var r = {};
require.r(r);
require.d(r, {
  a: function() {
    return 1;
  },
  b: function() {
    return 2;
  }
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn folds_webpack_require_d_map_with_one_export() {
    let input = r#"
const layout = {};
require.r(layout);
require.d(layout, {
  spacing: ()=>gap
});
const gap = 4;
use(layout);
"#;
    let expected = r#"
const layout = {
  get spacing() {
    return gap;
  }
};
const gap = 4;
use(layout);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn folds_webpack_require_d_map_after_an_export_specifier() {
    // shape: producer webpack@5 module concatenation, a namespace object that
    // another module imports by name.
    let input = r#"
const layout = {};
export { layout as L };
require.r(layout);
require.d(layout, {
  spacing: ()=>gap,
  columns: ()=>count
});
const gap = 4;
const count = 12;
"#;
    let expected = r#"
const layout = {
  get spacing() {
    return gap;
  },
  get columns() {
    return count;
  }
};
export { layout as L };
const gap = 4;
const count = 12;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn folds_webpack_require_d_map_after_functions_that_read_the_namespace() {
    // shape: producer webpack@5.111.1 mode=production (Terser), which moves
    // the declarations ahead of the definitions.
    let input = r#"
import { first } from "./module-1.js";
const layout = {};
const theme = {};
function keys() {
  return Object.keys(layout);
}
export function themeKeys() {
  return Object.keys(theme);
}
require.r(layout);
require.d(layout, {
  first: ()=>first
});
require.r(theme);
require.d(theme, {
  dark: ()=>first,
  light: ()=>first
});
export { keys };
"#;
    let expected = r#"
import { first } from "./module-1.js";
const layout = {
  get first() {
    return first;
  }
};
const theme = {
  get dark() {
    return first;
  },
  get light() {
    return first;
  }
};
function keys() {
  return Object.keys(layout);
}
export function themeKeys() {
  return Object.keys(theme);
}
export { keys };
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_webpack_require_d_map_when_a_reading_function_may_run_before_it() {
    let input = r#"
const layout = {};
function keys() {
  return Object.keys(layout);
}
start(keys);
require.r(layout);
require.d(layout, {
  spacing: ()=>gap,
  columns: ()=>count
});
"#;
    assert_eq_normalized(&apply(input), input);
}

#[test]
fn folds_webpack4_named_getters_after_the_namespace_marker() {
    // shape: producer webpack@4 module concatenation.
    let input = r#"
const layout = {};
require.r(layout);
require.d(layout, "spacing", function() {
  return gap;
});
require.d(layout, "max-columns", function() {
  return count;
});
const gap = 4;
const count = 12;
"#;
    let expected = r#"
const layout = {
  get spacing() {
    return gap;
  },
  get "max-columns"() {
    return count;
  }
};
const gap = 4;
const count = 12;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_webpack4_named_getters_with_a_repeated_name() {
    // `require.d` keeps the first definition; an object literal keeps the last.
    let input = r#"
const layout = {};
require.r(layout);
require.d(layout, "spacing", function() {
  return gap;
});
require.d(layout, "spacing", function() {
  return count;
});
"#;
    assert_eq_normalized(&apply(input), input);
}

// shape: producer webpack@5.111 output.library type window, ES module entry
// with a constant export and one `require.d` call per group of definitions.
#[test]
fn folds_several_definition_calls_and_the_array_form() {
    let input = r#"
const layout = {};
require.r(layout);
require.d(layout, { spacing: () => gap });
const gap = 4;
require.d(layout, ["columns", () => count, "kind", 0, "grid", "depth", 0, -1, "none", 0, undefined]);
const count = 12;
window.layout = layout;
"#;
    let expected = r#"
const layout = {
  get spacing() {
    return gap;
  },
  get columns() {
    return count;
  },
  get kind() {
    return "grid";
  },
  get depth() {
    return -1;
  },
  get none() {
    return undefined;
  }
};
const gap = 4;
const count = 12;
window.layout = layout;
"#;
    assert_eq_normalized(&apply(input), expected);
}

// shape: producer webpack@5.111 output.library type window, not minified.
#[test]
fn folds_a_constant_listed_by_its_const_binding() {
    let input = r#"
const layout = {};
require.r(layout);
const kind = "grid";
require.d(layout, ["kind", 0, kind]);
window.layout = layout;
"#;
    let expected = r#"
const layout = {
  get kind() {
    return kind;
  }
};
const kind = "grid";
window.layout = layout;
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn preserves_a_definition_by_value_of_a_later_or_writable_binding() {
    for input in [
        "const layout = {};\nrequire.r(layout);\nlet kind = 1;\nrequire.d(layout, [\"kind\", 0, kind]);\nkind = 2;\n",
        "const layout = {};\nrequire.r(layout);\nrequire.d(layout, [\"kind\", 0, kind]);\nconst kind = 1;\n",
    ] {
        assert_eq_normalized(&apply(input), input);
    }
}

// shape: producer webpack@5.111 output.library type window, export default.
#[test]
fn folds_definitions_without_the_marker() {
    let input = r#"
const layout = {};
class Grid {}
require.d(layout, { default: () => Grid });
window.Grid = layout.default;
"#;
    let expected = r#"
const layout = {
  get default() {
    return Grid;
  }
};
class Grid {}
window.Grid = layout.default;
"#;
    assert_eq_normalized(&apply(input), expected);
}

// shape: producer webpack@5.111 (module concatenation): the namespace of a
// module with no exports, used as a value.
#[test]
fn drops_the_marker_of_a_namespace_without_exports() {
    let input = r#"
const layout = {};
require.r(layout);
use(layout);
"#;
    let expected = r#"
const layout = {};
use(layout);
"#;
    assert_eq_normalized(&apply(input), expected);
}

#[test]
fn a_definition_call_repeating_a_name_stays() {
    // `require.d` keeps the first definition; an object literal keeps the last.
    let output = apply(
        r#"
const layout = {};
require.r(layout);
require.d(layout, { spacing: () => gap });
require.d(layout, ["spacing", () => count]);
"#,
    );
    assert!(output.contains("return gap"), "got:\n{output}");
    assert!(
        output.contains(r#"require.d(layout, ["#) && !output.contains("return count"),
        "got:\n{output}"
    );
}

#[test]
fn preserves_array_definitions_that_are_not_constants_or_getters() {
    for definitions in [
        r#"["kind", 0, compute()]"#,
        r#"["kind", 0]"#,
        r#"["kind", 1, "grid"]"#,
        r#"["kind", value]"#,
        r#"[...names]"#,
        r#"["kind", 0, "grid", "kind", 0, "flex"]"#,
    ] {
        let input = format!(
            "const layout = {{}};\nrequire.r(layout);\nrequire.d(layout, {definitions});\n"
        );
        assert_eq_normalized(&apply(&input), &input);
    }
}
