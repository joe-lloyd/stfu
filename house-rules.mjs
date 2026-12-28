import { dirname, join, relative, resolve, sep } from "node:path";
import contract from "./architecture.json" with { type: "json" };

const ALLOWED_TOOL_COMMENT = /^(\s*@ts-expect-error\s+\S|\s*prettier-ignore|\s*[cv]8 ignore|\s*istanbul ignore|\/\s*<reference\s)/;
const PROOF_CONTRACT = /^@ (verify|requires|ensures|invariant|decreases|pure|ghost|assert)\b/;
const PROOF_SHORTCUT = /^@ (assume|havoc|autohavoc|extern|impure|skip|type|declare-type)\b/;
const DIRECTIVE = /^\s*(eslint|oxlint)-(?<kind>disable-next-line|disable-line|disable|enable)(?<rest>[\s\S]*)$/;

const LOCKED_RULES = new Set([
  "max-lines",
  "max-lines-per-function",
  "complexity",
  "max-depth",
  "max-nested-callbacks",
  "max-params",
  "max-statements",
  "no-nested-ternary",
  "ban-ts-comment",
  "consistent-type-assertions",
  "no-explicit-any",
  "no-non-null-assertion",
  "no-restricted-imports",
  "no-restricted-globals",
  "no-restricted-properties",
  "forbid-elements",
  "no-comments",
  "no-identical-functions",
  "no-duplicated-branches",
  "no-duplicate-string",
  "no-internal-mocks",
  "no-restricted-matchers",
  "no-restricted-vi-methods",
  "prefer-called-with",
  "no-conditional-in-test",
  "max-nested-describe",
  "no-wait-for-timeout",
  "no-networkidle",
  "no-force-option",
  "no-skipped-test",
  "prefer-web-first-assertions",
  "layers",
  "module-index",
]);

function splitDirective(rest) {
  const separator = rest.indexOf("--");
  if (separator === -1) return { rules: rest, reason: "" };
  return { rules: rest.slice(0, separator), reason: rest.slice(separator + 2).trim() };
}

function lockedRuleIn(rules) {
  const names = rules.split(/[\s,]+/).filter(Boolean);
  if (names.length === 0) return "every rule";
  return names.find((name) => LOCKED_RULES.has(name.split("/").at(-1)));
}

function problemWith(comment) {
  if (comment.type === "Shebang" || ALLOWED_TOOL_COMMENT.test(comment.value)) return undefined;
  if (comment.type === "Line" && PROOF_CONTRACT.test(comment.value)) return undefined;
  if (PROOF_SHORTCUT.test(comment.value)) return { messageId: "unproven" };
  const directive = DIRECTIVE.exec(comment.value);
  if (!directive?.groups) return { messageId: "comment" };
  if (directive.groups.kind !== "disable-next-line") return { messageId: "scope" };
  const { rules, reason } = splitDirective(directive.groups.rest);
  if (reason === "") return { messageId: "reason" };
  const locked = lockedRuleIn(rules);
  return locked === undefined ? undefined : { messageId: "locked", data: { rule: locked } };
}

const noComments = {
  meta: {
    type: "suggestion",
    schema: [],
    messages: {
      comment: "Delete this comment. Rename or extract until the code says it. Only tool directives with a reason are allowed.",
      scope: "Disable one rule on the next line only, with eslint-disable-next-line or oxlint-disable-next-line.",
      reason: "Give the directive a reason after ` -- `.",
      unproven: "This line tells the prover to trust instead of check. Prove it, or move the code out of the proven function.",
      locked: "{{rule}} has no escape hatch. Change the code instead.",
    },
  },
  create(context) {
    return {
      Program() {
        for (const comment of context.sourceCode.getAllComments()) {
          const problem = problemWith(comment);
          if (problem) context.report({ loc: comment.loc, ...problem });
        }
      },
    };
  },
};

const MOCK_METHODS = new Set(["mock", "doMock", "importMock"]);
const OWN_MODULE = /^(\.{1,2}\/|\/|@\/|~\/|src\/)/;

function mockedPath(node) {
  const { callee } = node;
  if (callee.type !== "MemberExpression" || callee.object.type !== "Identifier") return undefined;
  if (!["vi", "jest"].includes(callee.object.name) || !MOCK_METHODS.has(callee.property.name)) return undefined;
  const [target] = node.arguments;
  const literal = target?.type === "ImportExpression" ? target.source : target;
  return literal?.type === "Literal" && typeof literal.value === "string" ? literal.value : undefined;
}

const noInternalMocks = {
  meta: {
    type: "problem",
    schema: [],
    messages: {
      internal:
        "Do not mock your own module {{path}}. Run the real code, and fake only the network edge, the clock or a third-party package.",
    },
  },
  create(context) {
    return {
      CallExpression(node) {
        const path = mockedPath(node);
        if (path !== undefined && OWN_MODULE.test(path)) context.report({ node, messageId: "internal", data: { path } });
      },
    };
  },
};

const CAPABILITY_GLOBALS = {
  clock: ["Date", "performance", "Temporal"],
  randomness: ["Math.random", "crypto"],
  io: [
    "fetch",
    "XMLHttpRequest",
    "WebSocket",
    "EventSource",
    "localStorage",
    "sessionStorage",
    "indexedDB",
    "caches",
    "document",
    "window",
    "navigator",
    "location",
    "globalThis",
  ],
  env: ["process"],
  logging: ["console"],
  timers: ["setTimeout", "setInterval", "setImmediate", "requestAnimationFrame", "requestIdleCallback", "queueMicrotask"],
};

function contractProblem(name, layer, names) {
  if (!Array.isArray(layer.imports)) return `layer ${name} needs an imports list`;
  const unknownLayer = layer.imports.find((other) => !names.includes(other));
  if (unknownLayer !== undefined) return `layer ${name} imports unknown layer ${unknownLayer}`;
  const unknownCapability = (layer.forbid ?? []).find((capability) => !Object.hasOwn(CAPABILITY_GLOBALS, capability));
  if (unknownCapability !== undefined) return `layer ${name} forbids unknown capability ${unknownCapability}`;
  return undefined;
}

function checkedContract(raw) {
  const names = Object.keys(raw.layers);
  for (const [name, layer] of Object.entries(raw.layers)) {
    const problem = contractProblem(name, layer, names);
    if (problem !== undefined) throw new Error(`architecture.json: ${problem}`);
  }
  return raw;
}

const ARCHITECTURE = checkedContract(contract);
const SOURCE_ROOT = join(import.meta.dirname, ARCHITECTURE.source);

function layerOf(path) {
  const [top] = relative(SOURCE_ROOT, path).split(sep);
  return top !== undefined && Object.hasOwn(ARCHITECTURE.layers, top) ? top : undefined;
}

function packageName(specifier) {
  const parts = specifier.split("/");
  return parts.slice(0, specifier.startsWith("@") ? 2 : 1).join("/");
}

function importVisitors(check) {
  const visit = (node) => {
    if (node.source?.type === "Literal" && typeof node.source.value === "string") check(node.source);
  };
  return { ImportDeclaration: visit, ExportNamedDeclaration: visit, ExportAllDeclaration: visit, ImportExpression: visit };
}

function packageProblem(name, specifier) {
  const allowed = ARCHITECTURE.layers[name].packages;
  const target = packageName(specifier);
  if (allowed === undefined || allowed.includes(target)) return undefined;
  return { messageId: "package", data: { layer: name, target } };
}

function importProblem(name, specifier, file) {
  if (!specifier.startsWith(".")) return packageProblem(name, specifier);
  const target = layerOf(resolve(dirname(file), specifier));
  if (target === name || ARCHITECTURE.layers[name].imports.includes(target)) return undefined;
  return { messageId: "layer", data: { layer: name, target: target ?? "the shell" } };
}

function memberName(identifier) {
  const { parent } = identifier;
  if (parent?.type !== "MemberExpression" || parent.object !== identifier || parent.computed) return undefined;
  return parent.property.name;
}

function globalReferences(scope, entry) {
  const [name, property] = entry.split(".");
  const declared = scope.set.get(name)?.references ?? [];
  const undeclared = scope.through.filter((reference) => reference.identifier.name === name);
  return [...declared, ...undeclared].filter(
    (reference) => reference.isValueReference && (property === undefined || memberName(reference.identifier) === property),
  );
}

function forbiddenUses(scope, layer) {
  return (ARCHITECTURE.layers[layer].forbid ?? []).flatMap((capability) =>
    CAPABILITY_GLOBALS[capability].flatMap((entry) =>
      globalReferences(scope, entry).map((reference) => ({ node: reference.identifier, data: { layer, entry, capability } })),
    ),
  );
}

const layers = {
  meta: {
    type: "problem",
    schema: [],
    messages: {
      layer: "{{layer}} may not import {{target}}. architecture.json lists the layers each layer may import.",
      package: "{{layer}} may not import {{target}}. Add a pure package to the layer's packages in architecture.json.",
      capability: "{{layer}} may not use {{entry}}, because architecture.json forbids {{capability}} there. Take the value as a parameter from the shell.",
    },
  },
  create(context) {
    const name = layerOf(context.filename);
    if (name === undefined) return {};
    return {
      ...importVisitors((source) => {
        const problem = importProblem(name, source.value, context.filename);
        if (problem !== undefined) context.report({ node: source, ...problem });
      }),
      Program(node) {
        const uses = forbiddenUses(context.sourceCode.getScope(node), name);
        for (const use of uses) context.report({ ...use, messageId: "capability" });
      },
    };
  },
};

const CODE_FILE = /\.[cm]?[jt]sx?$/;

function reachesInside(specifier) {
  if (!specifier.startsWith(".")) return false;
  const inner = specifier.split("/").filter((part) => part !== "." && part !== "..");
  const last = inner.at(-1) ?? "";
  const isAsset = last.includes(".") && !CODE_FILE.test(last);
  return inner.length > 1 && !isAsset && !/^index(\.[cm]?[jt]sx?)?$/.test(last);
}

const moduleIndex = {
  meta: {
    type: "suggestion",
    schema: [],
    messages: {
      deep: "Import {{module}} through its index. A folder is a module, and its index is its public API.",
    },
  },
  create(context) {
    return importVisitors((source) => {
      if (!reachesInside(source.value)) return;
      const module = source.value.slice(0, source.value.lastIndexOf("/"));
      context.report({ node: source, messageId: "deep", data: { module } });
    });
  },
};

const DECLARATIONS = new Set(["FunctionDeclaration", "TSDeclareFunction"]);
const SIGNATURE_OWNERS = new Set(["ExportDefaultDeclaration", "VariableDeclarator", "MethodDefinition", "PropertyDefinition"]);

function ownsSignature(node) {
  return DECLARATIONS.has(node.type) || SIGNATURE_OWNERS.has(node.parent?.type);
}

function isFlag(parameter) {
  const typed = parameter.type === "AssignmentPattern" ? parameter.left : parameter;
  const isBooleanDefault = parameter.type === "AssignmentPattern" && typeof parameter.right.value === "boolean";
  return typed.typeAnnotation?.typeAnnotation.type === "TSBooleanKeyword" || isBooleanDefault;
}

const noFlagParameters = {
  meta: {
    type: "suggestion",
    schema: [],
    messages: {
      flag: "{{name}} is a boolean flag next to other parameters. Split the function, or take a union that names each case.",
    },
  },
  create(context) {
    const check = (node) => {
      if (node.params.length < 2 || !ownsSignature(node)) return;
      for (const parameter of node.params.filter(isFlag)) {
        const name = parameter.type === "AssignmentPattern" ? parameter.left.name : parameter.name;
        context.report({ node: parameter, messageId: "flag", data: { name } });
      }
    };
    return { FunctionDeclaration: check, FunctionExpression: check, ArrowFunctionExpression: check, TSDeclareFunction: check };
  },
};

export default {
  meta: { name: "house" },
  rules: {
    "no-comments": noComments,
    "no-internal-mocks": noInternalMocks,
    layers,
    "module-index": moduleIndex,
    "no-flag-parameters": noFlagParameters,
  },
};
