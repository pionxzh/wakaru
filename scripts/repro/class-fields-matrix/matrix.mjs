#!/usr/bin/env node

import {
  babelPresetEnvBatch,
  batchRunner,
  runMatrix,
  standardLowerers,
  tscBatch,
  withTerserVariants,
} from "../lib/runner.mjs";
import { structuralValidator } from "../lib/compare.mjs";

const snippets = [
  {
    name: "instance-fields",
    source: `
class Store {
  name = "store";
  items = [];
  count = 0;
  add(item) { this.items.push(item); this.count++; }
}
use(new Store());
`,
  },
  {
    name: "instance-field-with-constructor",
    source: `
class Store {
  name = "store";
  constructor(size) { this.size = size; }
}
use(new Store(1));
`,
  },
  {
    name: "derived-instance-field",
    source: `
class Store extends Base {
  name = "store";
  read() { return super.read() + this.name; }
}
use(new Store());
`,
  },
  {
    name: "derived-field-with-constructor",
    source: `
class Store extends Base {
  name = "store";
  constructor(size) { super(size); this.size = size; }
}
use(new Store(1));
`,
  },
  {
    name: "arrow-field",
    source: `
class Button {
  clicks = 0;
  onClick = () => { this.clicks++; };
}
use(new Button());
`,
  },
  {
    name: "uninitialized-field",
    source: `
class Store {
  value;
  read() { return this.value; }
}
use(new Store());
`,
  },
  {
    name: "quoted-key-field",
    source: `
class Store {
  "data-id" = 1;
  read() { return this["data-id"]; }
}
use(new Store());
`,
  },
  {
    name: "static-fields",
    source: `
class Store {
  static version = "1.0";
  static defaults = { name: "store" };
}
use(Store);
`,
  },
  {
    name: "static-self-reference",
    source: `
class Store {
  static instance = new Store();
  static read() { return Store.instance; }
}
use(Store);
`,
  },
  {
    name: "private-field",
    source: `
class Counter {
  #count = 0;
  read() { return this.#count; }
  write(value) { this.#count = value; }
}
use(new Counter());
`,
  },
  {
    name: "private-field-update",
    source: `
class Counter {
  #count = 0;
  next() { this.#count += 2; return this.#count; }
}
use(new Counter());
`,
  },
  {
    name: "private-method",
    source: `
class Counter {
  #step(value) { return value + 1; }
  next(value) { return this.#step(value); }
}
use(new Counter());
`,
  },
  {
    name: "static-private-field",
    source: `
class Counter {
  static #total = 0;
  static read() { return Counter.#total; }
}
use(Counter);
`,
  },
  {
    name: "private-brand-check",
    source: `
class Counter {
  #count = 0;
  static is(value) { return #count in value; }
}
use(Counter);
`,
  },
];

const allSources = snippets.map((snippet) => snippet.source);

const transformers = [
  ...withTerserVariants(
    "babel-7.29-preset-env-ie11",
    allSources,
    batchRunner(() => babelPresetEnvBatch(allSources, { modules: false })),
  ),
  ...withTerserVariants(
    "babel-7.29-preset-env-chrome61",
    allSources,
    batchRunner(() => babelPresetEnvBatch(allSources, { modules: false, targets: { chrome: "61" } })),
  ),
  ...withTerserVariants("tsc-es2015", allSources, batchRunner(() => tscBatch(allSources, { target: "ES2015" }))),
  ...standardLowerers(allSources),
];

runMatrix({
  name: "class-fields",
  snippets,
  transformers,
  ...structuralValidator(),
});
