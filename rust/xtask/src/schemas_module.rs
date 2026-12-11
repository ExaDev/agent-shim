//! `schemas`: the module of the package's Standard Schemas, one frozen object for each configuration schema a document can be read as, written beside the files the shared generator writes. Each holds the schema's JSON Schema and a `validate` that hands the value to the wasm module, so what is accepted is exactly what the Rust types read.

use std::fs;
use std::path::Path;

use agent_shim_core::config_schemas::{
    READ_TYPES, SCHEMAS, is_readable, json_schema_of, read_type_of, typescript,
};
use wasm_npm::{Companion, Package};

/// Writes `schemas.js` and `schemas.d.ts` into the generated directory.
pub struct Schemas;

impl Companion for Schemas {
    fn write(&self, package: &Package<'_>, dist: &Path) -> Result<(), String> {
        for (name, contents) in [
            ("schemas.js", schemas_js(package)),
            ("schemas.d.ts", schemas_declarations()),
        ] {
            fs::write(dist.join(name), contents).map_err(|error| format!("{name}: {error}"))?;
        }
        Ok(())
    }
}

/// The Standard Schema v1 types (https://standardschema.dev), which the spec asks a library to copy into its own declarations so that a consumer needs no dependency to read them.
const STANDARD_SCHEMA_TYPES: &str = r#"/** The Standard Schema interface (https://standardschema.dev), version 1. */
export interface StandardSchemaV1<Input = unknown, Output = Input> {
  readonly "~standard": StandardSchemaV1.Props<Input, Output>;
}

export declare namespace StandardSchemaV1 {
  interface Props<Input = unknown, Output = Input> {
    readonly version: 1;
    readonly vendor: string;
    readonly validate: (value: unknown) => Result<Output> | Promise<Result<Output>>;
    readonly types?: Types<Input, Output> | undefined;
  }
  type Result<Output> = SuccessResult<Output> | FailureResult;
  interface SuccessResult<Output> {
    readonly value: Output;
    readonly issues?: undefined;
  }
  interface FailureResult {
    readonly issues: ReadonlyArray<Issue>;
  }
  interface Issue {
    readonly message: string;
    readonly path?: ReadonlyArray<PropertyKey | PathSegment> | undefined;
  }
  interface PathSegment {
    readonly key: PropertyKey;
  }
  interface Types<Input = unknown, Output = Input> {
    readonly input: Input;
    readonly output: Output;
  }
  type InferInput<Schema extends StandardSchemaV1> = NonNullable<Schema["~standard"]["types"]>["input"];
  type InferOutput<Schema extends StandardSchemaV1> = NonNullable<Schema["~standard"]["types"]>["output"];
}

/** A JSON Schema document, which refers to its definitions as `#/$defs/<name>`. */
export interface JsonSchema {
  readonly [key: string]: unknown;
}
"#;

/// A JSON string literal of the text, which a JavaScript module holds as source.
fn js_text(text: &str) -> String {
    serde_json::Value::String(text.to_owned()).to_string()
}

/// The names the module exports a schema under: the corpus' name for the schema, which is the name of the schema of the list followed by `Schema`.
fn readable() -> impl Iterator<Item = (&'static str, String)> {
    SCHEMAS
        .iter()
        .filter(|schema| is_readable(schema.name))
        .map(|schema| (schema.name, format!("{}Schema", schema.name)))
}

/// The generated module: the host's own time zone and URL checks, which the schemas that need them are told, and one frozen Standard Schema for each readable schema.
fn schemas_js(package: &Package<'_>) -> String {
    let mut text = format!(
        "import \"#init\";\nimport {{ readConfig, validateConfig }} from \"./{glue}.js\";\n\n",
        glue = package.glue
    );
    text.push_str(
        "function freeze(value) {\n  if (typeof value === \"object\" && value !== null && !Object.isFrozen(value)) {\n    Object.values(value).forEach(freeze);\n    Object.freeze(value);\n  }\n  return value;\n}\n\n",
    );
    text.push_str(
        "function isTimeZone(name) {\n  try {\n    new Intl.DateTimeFormat(\"en\", { timeZone: name });\n    return true;\n  } catch {\n    return false;\n  }\n}\n\n",
    );
    text.push_str(
        "function parseUrl(text) {\n  try {\n    const url = new URL(text);\n    return { protocol: url.protocol, port: url.port };\n  } catch {\n    return null;\n  }\n}\n\n",
    );
    text.push_str(
        "// The Rust reader writes the keys of an object in its own order; what a caller reads is in the order the document gave them (the entries of a file are ordered by it), with any key the reader added after them.\nfunction inOrderOf(raw, data) {\n  if (Array.isArray(data)) return data.map((item, index) => inOrderOf(Array.isArray(raw) ? raw[index] : undefined, item));\n  if (typeof data !== \"object\" || data === null) return data;\n  const given = typeof raw === \"object\" && raw !== null && !Array.isArray(raw) ? raw : {};\n  const ordered = {};\n  for (const key of Object.keys(given)) if (Object.hasOwn(data, key)) ordered[key] = inOrderOf(given[key], data[key]);\n  for (const key of Object.keys(data)) if (!Object.hasOwn(ordered, key)) ordered[key] = inOrderOf(undefined, data[key]);\n  return ordered;\n}\n\n",
    );
    text.push_str(
        "// An issue is the keys from the document's root to the member (empty for the root), what is wrong there, and what kind of problem it is.\nfunction issuesOf(issues) {\n  return issues.map((issue) => ({ message: issue.message, path: issue.path, kind: issue.kind }));\n}\n\n",
    );
    text.push_str(
        "/** The error `parse` throws: the issues of the document, each the keys from its root to the member the schema refuses. */\nexport class ConfigParseError extends Error {\n  constructor(issues) {\n    super(`the document is not valid at: ${issues.map((issue) => issue.path.join(\".\") || \"(root)\").join(\", \")}`);\n    this.name = \"ConfigParseError\";\n    this.issues = issues;\n  }\n}\n\n",
    );
    text.push_str(
        "function schema(name, source) {\n  const read = (value) => {\n    const answer = readConfig(name, value, isTimeZone, parseUrl);\n    return answer.ok ? { ok: true, data: inOrderOf(value, answer.data) } : answer;\n  };\n  const safeParse = (value) => {\n    const answer = read(value);\n    return answer.ok ? { success: true, data: answer.data } : { success: false, error: { issues: issuesOf(answer.issues) } };\n  };\n  return Object.freeze({\n    \"~standard\": Object.freeze({\n      version: 1,\n      vendor: \"agent-shim\",\n      validate: (value) => {\n        const answer = read(value);\n        return answer.ok ? { value: answer.data } : { issues: issuesOf(answer.issues) };\n      },\n    }),\n    jsonSchema: freeze(JSON.parse(source)),\n    safeParse,\n    parse: (value) => {\n      const result = safeParse(value);\n      if (!result.success) throw new ConfigParseError(result.error.issues);\n      return result.data;\n    },\n  });\n}\n\n",
    );
    text.push_str(
        "/** A document read as the schema called `name` (`EntriesSchema` and the rest of the names the corpus uses), answered as the corpus records it: `{ ok: true, data }` or `{ ok: false, paths }`. */\nexport function validateDocument(name, value) {\n  return validateConfig(name, value, isTimeZone, parseUrl);\n}\n\n",
    );
    for (name, exported) in readable() {
        let source = json_schema_of(name)
            .map(|document| document.to_string())
            .unwrap_or_default();
        text.push_str(&format!(
            "export const {exported} = schema({exported_text}, {source});\n",
            exported_text = js_text(&exported),
            source = js_text(&source)
        ));
    }
    text
}

/// The declarations of the module: the Standard Schema types, every type the schemas read, and the type of every exported schema.
fn schemas_declarations() -> String {
    let mut text =
        String::from("import type { StatuslineSettings } from \"../src/config/statusline\";\n\n");
    text.push_str(STANDARD_SCHEMA_TYPES);
    text.push_str(
        "\n/** One place a document is refused at: the keys from its root to the member (empty for the root itself), what is wrong there, and its kind. */\nexport interface ConfigIssue {\n  readonly message: string;\n  readonly path: readonly string[];\n  /** `unexpectedProperty` for a key a closed object declares no field for, `other` for every other problem. */\n  readonly kind: \"unexpectedProperty\" | \"other\";\n}\n\n/** The error `parse` throws. */\nexport declare class ConfigParseError extends Error {\n  readonly issues: readonly ConfigIssue[];\n  constructor(issues: readonly ConfigIssue[]);\n}\n\n/** What `safeParse` returns: the value the document parses to, or every place it is refused at. */\nexport type ConfigParseResult<T> =\n  | { readonly success: true; readonly data: T }\n  | { readonly success: false; readonly error: { readonly issues: readonly ConfigIssue[] } };\n\n/** A schema of this package: a Standard Schema whose `validate` reads a value as the Rust type does, its JSON Schema (with the definitions it refers to under `$defs`), and `safeParse` and `parse`, which read a document the same way and answer in the shape the callers use. */\nexport interface AgentShimSchema<T> extends StandardSchemaV1<unknown, T> {\n  readonly jsonSchema: JsonSchema;\n  safeParse(value: unknown): ConfigParseResult<T>;\n  parse(value: unknown): T;\n}\n\n",
    );
    text.push_str("\n/** A document read as the schema called `name`, answered as the corpus records it. */\nexport declare function validateDocument(name: string, value: unknown): unknown;\n\n");
    // The statusline block is an open object here, checked by the statusline's own layer check; its TypeScript type is the statusline module's, so a reader of a launch block sees the settings it may hold.
    text.push_str(&typescript().replace(
        "statusline?: { [key: string]: unknown };",
        "statusline?: StatuslineSettings;",
    ));
    for (_, _, declaration) in READ_TYPES {
        text.push_str(declaration);
        text.push('\n');
    }
    text.push('\n');
    for schema in SCHEMAS.iter().filter(|schema| is_readable(schema.name)) {
        text.push_str(&format!(
            "export declare const {}Schema: AgentShimSchema<{}>;\n",
            schema.name,
            read_type_of(schema.name).unwrap_or(schema.type_name)
        ));
    }
    text
}
