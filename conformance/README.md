# Conformance corpus

Language-neutral cases that pin the behaviour of agent-shim. Every implementation of a module (the TypeScript source, the native Rust crates and the wasm builds) runs the same cases, so a port is correct when it passes what the original passes.

## Layout

```
conformance/
  README.md                  this file
  case.schema.json           JSON Schema of a corpus file
  manifest.json              what the corpus holds
  manifest.schema.json       JSON Schema of the manifest
  scrub-allow.json           deliberate exceptions to the scrub check, each with a reason
  runner/                    the TypeScript runner, and the wasm runners for Node, Chromium and workerd
  fixtures/                  data the runners test themselves with
  <kind>/<name>.json         the cases
```

The files are UTF-8 (a loader refuses a file that is not, rather than reading replacement characters) and canonical JSON, which a loader refuses any other form of, so a case changes in a diff and in no other way:

- Object keys are in UTF-16 code unit order, so `"10"` comes before `"9"`. A loader that builds objects must not let its language reorder integer-like keys (JavaScript puts them first, in numeric order); it writes and compares keys in the sorted order. A key holds no unpaired surrogate.
- Two-space indent, one element per line, an empty array or object as `[]` or `{}`, a final newline, and a space after the colon.
- A number is written as JavaScript writes it: an integer as digits, a fraction in its shortest form that reads back as the same number (`1.5`, never `1.50`), and no exponent form for a number that is within the integer cap. A number the cap or this form cannot hold is not in a corpus file.
- A string is written with only the escapes JSON requires: `\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`, and `\u00xx` in lower case for any other control character. Everything else is written as itself, a non-ASCII character, a solidus, U+2028 and U+007F included.

### Which files are corpus files

Every loader applies this one rule, and each runs it over `fixtures/loader-selection` (a tree, and the files it must select and the entries it must refuse) so the loaders cannot disagree:

- A name that starts with a dot is ignored, at any depth.
- A directory called `fixtures`, `schema` or `runner` is skipped, at any depth, directly under the root included. It holds data cases refer to or the runners themselves, never cases.
- A name is lower-case ASCII letters, digits, dots, hyphens and underscores, and starts with a letter or digit, so every loader orders names the same way. The root's own files are the exception. A name that is not is a failure.
- A corpus file is a `.json` file at `<kind>/<name>.json`. The directory names the kind of the cases it holds, and a file takes its name from the test file it was extracted from (`names.json` from `names.test.ts`).
- The root holds only the files in the layout above.
- Files and problems are listed in UTF-16 code unit order, directory by directory.
- Anything else, a stray file, a file of another type, a file or directory at another depth, is a failure in every loader, never ignored by one.

### The manifest

`manifest.json` records, for every corpus file, its case count and the ids of the cases each implementation skips (`skip.ts` and `skip.rust`), each list in ascending order. Every runner checks the corpus against it and fails on any difference. A runner also counts, for its own implementation, the cases it executes and the cases it skips, and asserts that the sum is the manifest's total and that every case it skips is a case the manifest lists for it. The TypeScript runner counts the cases it registers when it collects them, so the check holds whatever the run does with the registered tests (a name filter, a bail, a retry, a shuffled order).

## Cases

Every case has:

- `id`: unique across the whole corpus, in lower-case ASCII letters, digits, dots, hyphens and underscores.
- `from`: either `<test file>.test.ts: <describe> > <test>`, the original test title the case came from, so a failure points back to the behaviour it pinned, or `recorded: <source file> (<what>)` for a recorded case. The schema and every loader refuse a `from` in neither form. Where the original asserted less than the case records, a case records the stronger expectation.
- `kind`: selects the shape below, and is the name of the directory the file is in.
- `skip`, optional, with a `reason` that says why: `ts` for a case the TypeScript implementation skips, `rust` for a case the Rust implementation skips. The axis is the implementation, never the host: a wasm build of the Rust code is `rust` wherever it runs (native, Node, a browser or Workers), and a skipped case is skipped in every build and on every host. A case one implementation cannot run carries it; nothing else does. A `reason` without `skip`, or a `skip` without a `reason`, is refused.

A case comes from an existing test, with the same inputs and the same expectation, and an expectation is never weaker than the original's. The exception is a recorded case: one written for the corpus because no test covered the behaviour, whose expectation is what the TypeScript implementation does today. Its `from` starts `recorded:` and names the source file the behaviour comes from, so a reader can tell a pinned original from a recorded behaviour, and a loader checks the form. A recorded behaviour that is a defect is fixed and its case changed together, never left pinned.

A behaviour that is not a function of a case's inputs (what the host's filesystem does with letter case, what the process environment holds) is not a case. Its test stays with the implementation that has it.

### Values

A value in `args` or `expect` is any JSON value, and an implementation may need a value JSON cannot carry. These objects stand for them, and any other object with a key that starts with `$` is refused:

- `{ "$number": "-0" }`, or `"NaN"`, `"Infinity"`, `"-Infinity"`: the number. A plain `-0` is refused, since canonical JSON cannot tell it from `0`.
- `{ "$undefined": true }`: the JavaScript value `undefined`. Where the language has it, an object member with it is kept as a member whose value is undefined; where it does not, the member is left out and an expected result with it is no result. A case that depends on the member being kept (`canonical-json.members-and-undefined`) tests nothing in an implementation with no undefined, and that implementation marks it `skip` with the reason.
- `{ "$object": [["b", 1], ["a", 2]] }`: an object whose members are in the order given. A canonical file sorts every object's keys, so this is how a case gives an input whose behaviour depends on member order. A name is not an integer index (`"1"`), which JavaScript orders first whatever the pair order, and no name is repeated: the schema refuses the first and every loader the second, each with a fixture. Trilean's corpus format also writes canonical JSON and has no such encoding, so a case there cannot pin member order; the two formats can adopt this one when it needs to.
- `{ "codeUnits": [97, 98] }`: text, below. An object whose only key is `codeUnits` is always text.

Integers are at most 2^53-1, the largest the JavaScript runners hold exactly. A file with a larger integer is refused, and so is one that writes an integer as `97.0`, which is not canonical.

### Text

Every string in a value (an argument or an expected result) or in a message fragment is a sequence of UTF-16 code units, and every index counts UTF-16 code units, which is what the TypeScript implementation is in. Such a string takes either form:

- a JSON string, which must be well-formed Unicode (no unpaired surrogate escape), so every loader can read it; or
- `{ "codeUnits": [<0..65535>, ...] }`, for content a JSON string cannot carry, an unpaired surrogate.

A loader reads both into the same code unit sequence; `fixtures/text-forms/pairs.json` lists texts with their code units, and every loader checks they agree. A loader that cannot decode a string into code units, or that reads one in scalar values or bytes, is wrong: an emoji is two code units, and an index after it counts two.

### Kind `function`

A call of exported functions with plain inputs, for the pure helpers and the rules built on them.

```json
{
  "id": "paths.resolve-home.fresh-installation",
  "from": "paths.test.ts: resolveAgentShimHome > uses ~/.agent-shim on a fresh installation",
  "kind": "function",
  "steps": [
    { "fn": "resolveAgentShimHome", "args": [{}, "/h", false], "expect": { "value": "/h/.agent-shim" } }
  ]
}
```

- `steps`: one or more calls, run in order, each of which must hold. A function is named in `fn` and is looked up in a table the runner supplies, since the name is the contract and the implementation is each runner's own. A name with a dot (`FileNameSchema.accepts`) is still one name.
- `args`: the arguments. An argument an implementation cannot take as plain data is adapted by that implementation's table, and the case says what the data means: for `resolveAgentShimHome` the third argument is `true` (every directory exists), `false` (none does) or the list of paths that do.
- `select`, optional: a list of keys to follow into the result before comparing.
- `expect`: `{ "value": <value> }`, the result equals the value (strict equality, `-0` told from `0`), or `{ "throws": { "name": <error name>, "message": { "startsWith"?: <text>, "contains"?: [<text>, ...] } } }`, the call throws an error with that `name`, whose message starts with `startsWith` and holds each fragment of `contains` in order, each after the end of the one before. The `message` is optional, and holds at least one of its two keys.
- `files`, optional: a file tree made before the steps, in a fresh directory of its own. A path is relative and has no `..`; an entry is text, `{ "base64": ... }` for exact bytes, `{ "symlink": <target> }` or `{ "directory": true }`. A string argument, expected result or link target that starts with `$TMP` has the directory's real path (with every link in it resolved) in its place, so a case holds wherever it runs.
- Paths in `function` cases are POSIX paths.
- A `Map` in an argument or a result is written as an array of `[key, value]` pairs in insertion order, and the order is part of the value. A fact manifest's `entries` is such a list. A result's function members (a compiled rule's `matches`) are left out of what a case sees; a case that needs a closure's answer gives the closure's own arguments after the function's, as `compileMatcher` takes the pattern and then the path. An argument that is a function in the source is data the case explains: a profile loader is the object of the profiles it finds, each as `{ profile }` with an optional `entryOrder` and `filepath`, and a readable-directory predicate is the list of directories that are not readable (or `allUnreadable`).
- A function name with a dot after the function's own (`compareSpecificity.sign`, `resolveDecisions.shared`) is that function read through one adapter in the call table, which returns what the original test asserted of the result: a sign, a list of diagnostic codes, whether a list holds an item, one decision's field. A case then records what its test asserted and no more: the exact text or number where the test asserted it, otherwise the code, the kind, the count or the sign. The cases that carry message text are the ones that name `reasonContains`, `messageContains` or `firstDetailContains`.

## Rules the schema cannot express

Each loader enforces these beside the schema:

- A file is canonical JSON, and holds no integer above 2^53-1, no `-0` and no unpaired surrogate in a string or an object key.
- No `$object` names a member twice.
- A case id is not used twice, within a file or across files.
- A case's `kind` is the name of its file's directory.
- A manifest's `skip` lists are in ascending order.
- The corpus matches the manifest: the same files, each with the same case count and the same skipped ids for each implementation.

Every rule above has a negative fixture, and every negative fixture has a repaired twin of the same name that differs by that one defect and is valid, so a fixture cannot stay rejected for another reason: a loader asserts both. A rule about one file has a file in `fixtures/invalid-cases` (twin in `fixtures/repaired-cases`); a rule about the manifest has a file in `fixtures/manifests/invalid` (twin in `fixtures/manifests/repaired`); a rule across files, or between the corpus and its manifest, has a whole corpus root in `fixtures/corpora/invalid` (twin in `fixtures/corpora/repaired`), loaded the way the real corpus is, with the real schemas. `fixtures/valid-cases` and `fixtures/manifests/valid` hold files every loader must accept, the bounds of every number among them. A file a loader cannot parse counts as rejected, which is how a loader meets an unpaired surrogate escape. Every real corpus file must be accepted by every loader. A rule added to the format gets a fixture and its twin in the same commit.

### Which loader asserts what

The TypeScript runner (`conformance/runner/run.mjs`, run by `src/conformance.repo.test.ts` inside `pnpm test`) is the only loader that exists, and it asserts all of it: that every invalid file is refused and its repaired twin accepted, the same for manifests and for whole corpus roots, that every valid file is accepted, the loader-selection tree, the text forms, and the real corpus against its manifest. The Rust harness (`rust/tests/agent-shim-conformance`) has no loader and asserts none of these; it executes nothing. A Rust module is ported only once the Rust loader asserts every fixture pair and the loader-selection and text-form fixtures, so that until then the corpus pins the TypeScript behaviour and nothing in Rust.

The wasm runners (`conformance/runner/wasm-node.mjs`, `wasm-chromium.mjs` and `wasm-workerd.mjs`, run by the `wasm-conformance` job of `ci.yml`) check the package as a consumer receives it: the tarball `npm pack` makes is unpacked, its `agent-shim/wasm` entry is bundled for each runtime, and `wasm-core.mjs`, which imports nothing, runs the steps of the `function` cases that call a function the entry exports and counts every other step as skipped. It reads no `files` tree and no `throws` expectation, so a case that needs either is skipped whole, and a run that executes no step fails. `src/conformance/wasmCore.test.ts` pins the core to the corpus and shows it fails for a wrong answer.

## Kept tests

A module whose tests moved to the corpus keeps a test only when the test is not a function of its inputs: it reads the process environment the run started with, depends on what the filesystem does with letter case, or makes files in a store. Each such test is a row here, written as the suite's own listing names it: the file relative to `src/` (relative to the repository root outside `src/`), then the title path as a case's `from` writes it (`<describe> > <test>`), then the reason. A pipe in a title is written `\|`.

A file comes into scope when the `from` of some case names it or a row below names it, and stays in scope while either does. A test in a file in scope must be the source of a case or a row. A test cannot leave scope by renaming its file: the row names the old file, and a row for a test that does not exist fails the guard, so the rename has to change the row, which puts the new file in scope. Titles are matched exactly, as the listing resolves them (an `each` title is its expanded text, and a computed title is its computed text), so a title that changes between runs (one that holds a process id, a time or a random value) or between platforms (one that holds the platform, a temporary directory or a path) matches nothing on at least one of them and fails: the guard reports it as a test with no case and no row, and the deleted-test check reports it as an unstable title or as deleted. Give such a test a stable title.

`src/conformance/keptTests.repo.test.ts` runs the guard inside `pnpm test`. It lists the suite with vitest's own listing and fails for a row that names no test, a repeated row, a test in a file in scope with no case and no row, a test that is both a row and a case's source, and a dropped row (below) whose test exists.

| file | test | reason |
| --- | --- | --- |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: no rules | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a category toggle only | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: an exact rule two levels down | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: an exact rule three levels down | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a rule on a top-level directory | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a glob under projects | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a glob with a wildcard segment in the middle | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a leading wildcard | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a brace group containing a slash | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a rule beneath a rule | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a size condition | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: an environment condition on a nested directory | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: an environment condition on a top-level directory | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm and the same decisions for top-level entries as the full walk: a branch condition beside an unconditional rule | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > resolves the same farm as the full walk for every combination of a pool of rules, conditional and glob forms included | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > records only top-level entries when no rule reaches inside a directory | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > enters only the directories on the way to a rule's target | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > enters every directory when a rule reads subtree aggregates, so the aggregates are complete | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > records the whole subtree of a conditional rule's directory, which the farm plans entry by entry, and nothing of unrelated directories | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/walkPolicy.test.ts | descendPolicy > does not walk below a directory a rule already covers whole | exercises the farm's directory walk (`buildEntryFacts` over a fake filesystem) and takes and returns function values, so it is not a function of data; it moves with the launcher and farm port |
| resolve/projects.test.ts | module surface > exports no decode function of any kind — the encoding is many-to-one and must never be inverted | reads the names a module exports, not a function of any input |
| resolve/conditions.test.ts | the fact manifest's directory aggregates > holds a directory's own mtime and size beside the latest mtime and total size of its subtree | asserts what the test helper that builds fact manifests computes, and the helper has other callers; the evaluation of those facts is the cases of resolve-conditions.json |
| paths.test.ts | resolveAgentShimHome > reads AGENT_SHIM_HOME from the environment | reads the process environment the run started with, which a case cannot hold |
| paths.test.ts | resolveLayoutPaths > resolves every path under the test-scoped AGENT_SHIM_HOME root | reads the process environment the run started with, which a case cannot hold |
| sameDirectory.test.ts | sameDirectory > is true for two spellings of a name only where the filesystem ignores case | depends on what the filesystem under the temporary directory does with letter case |
| sameDirectory.test.ts | ignoresCase > answers what the filesystem does with a name in the directory, without leaving anything behind | depends on what the filesystem under the temporary directory does with letter case |
| config/namesLength.test.ts | the longest name a profile, provider or identity may have > is created and removed as a configuration profile, and its worst-case temporary file can be written | makes files in the profile store, which is store behaviour and not a function of its inputs |
| config/namesLength.test.ts | the longest name a profile, provider or identity may have > is created and removed as a provider, and its worst-case temporary file can be written | makes files in the provider store, which is store behaviour and not a function of its inputs |
| config/namesLength.test.ts | the longest name a profile, provider or identity may have > is created as an identity, and the lock, scratch and previous entries a launch makes beside it can be made | makes files in the identity store, which is store behaviour and not a function of its inputs |

## Dropped tests

A test deleted without a case is a row here, in the same table form, with the reason it goes. The guard fails for a row whose test exists, so a row stays true only while the test is gone. The deleted-test check accepts a deleted test that is the source of a case or a row here, and nothing else: a kept row does not account for a deletion, since a kept row for a missing test fails the guard on its own. A test renamed, or moved to another file, is a deletion of its old identity and needs a row too, naming the new place as its reason.

| file | test | reason |
| --- | --- | --- |
| frontdoor/servedModelReportOrder.repo.test.ts | the one place a main-loop request's context is recorded > leaves routeOf and begin, the other members of deps and the top-level recordServing alone | renamed in the same file to "leaves routeOf, begin, the note of Claude ids, the other members of deps and the top-level recordServing alone", which also names the note of Claude ids the recorder leaves alone |
| conformance/keptTests.test.ts | the identity of a test > is read from a from that names a test, counting the cases that name it, and a recorded from names none | reworded when the cases of one test became one account; pinned by the same describe's test of the same name without the counting |
| conformance/keptTests.test.ts | two tests with one title > need one account each when both are deleted: one case is not enough, two cases or a case and a row are | reworded when the cases of one test became one account; pinned by the test that says a case and a row, or two rows, are needed |
| conformance/prePushSelection.repo.test.ts | the pre-push hook > runs the guard once, and only when the selection script says the push changes what it can be wrong about | reworded when the selection became a script that reads vitest's configuration; pinned by the test that runs the guard once, only when the selection says run |
| conformance/prePushSelection.repo.test.ts | which pushes run the kept-tests guard > does not run it for a push that changes only code the guard cannot be wrong about | reworded with the selection; pinned by the test that skips a push changing nothing the guard reads |
| conformance/prePushSelection.repo.test.ts | which pushes run the kept-tests guard > does not take a name that only resembles those paths | moved to src/conformance/guardSelection.test.ts, where the pure rule is tested with a name that only resembles a test file or an excluded path |
| conformance/prePushSelection.repo.test.ts | which pushes run the kept-tests guard > runs it for a push that changes a test file, whatever its directory, or a path under conformance/ or src/conformance/ | reworded with the selection; pinned by the test that runs it for a test file in any form vitest takes or a path under the two directories |
| connectorGrants.test.ts | connector id encoding > round-trips, and decodes nothing for a plain id | removed with the lender id encoding: Claude Code drops a list entry whose id is not one of the service's own, so a lent connector keeps its real id and nothing is encoded; pinned by `mergeConnectorLists > keeps a lender's own id and marks only its display name, leaving the borrower's own untouched` |
| connectorGrants.test.ts | connector id encoding > never collides with an id naming a lender whose own id contains the separator by accident of a real id's shape | removed with the lender id encoding; an id now has one owner by construction, pinned by `mergeConnectorLists > leaves out an entry whose id the list already holds, so an id never has two owners and the borrower's wins` |
| connectorGrants.test.ts | mergeConnectorLists > folds each lender's list in with a re-encoded id and a suffixed display name, and leaves the borrower's own untouched | reworded when a lent entry began keeping its real id; pinned by `mergeConnectorLists > keeps a lender's own id and marks only its display name, leaving the borrower's own untouched` |
| connectorGrants.test.ts | connectorBearerLender > names the lender for an id it encoded, while the grant still covers connectors | removed with the encoding: the owner of a connector id now comes from the door's memo of the list it served; pinned by `connectorProxyAuthorizationRewriter > swaps the bearer and keeps the connector's real id in the path for a lent connector call` |
| connectorGrants.test.ts | connectorBearerLender > is undefined for the borrower's own id, and for a lender id the grant no longer covers | removed with the encoding; pinned by `connectorProxyAuthorizationRewriter > changes nothing for the borrower's own connector, another host, or no capability` and `connectorProxyAuthorizationRewriter > stops swapping once the grant is gone, even for an id the door remembered` |
| connectorGrants.test.ts | connectorProxyServerId and connectorProxyPathFor > reads the id out of a proxy call's path, and nothing from any other path | moved under a describe that names only `connectorProxyServerId` when the path swap went; pinned by `connectorProxyServerId > reads the id out of a proxy call's path, and nothing from any other path` |
| connectorGrants.test.ts | connectorProxyServerId and connectorProxyPathFor > swaps only the id segment, keeping the query string and leaving a non-matching path alone | removed with the path swap: the path keeps the connector's real id, so nothing in it is rewritten; pinned by `connectorProxyAuthorizationRewriter > swaps the bearer and keeps the connector's real id in the path for a lent connector call` |
| connectorProxyAuth.test.ts | connectorProxyAuthorizationRewriter > swaps the bearer and the path for a borrowed connector call | reworded when the path stopped being rewritten; pinned by `connectorProxyAuthorizationRewriter > swaps the bearer and keeps the connector's real id in the path for a lent connector call` |
| config/load.test.ts | createExplorer > is only ever used through load(), never search() — search stops at the first ancestor config, which is the opposite of what this design needs | removed with cosmiconfig: the reader opens one exact path with `readFileSync` and has no search to be misused; pinned by the corpus cases of `config-read` |
| configFileNotJson.test.ts | a config file that is not JSON, read through cosmiconfig > is reported the same way for a YAML file the parser rejects, whose own message quotes a snippet | removed with YAML support: every file the project reads is JSON, so a file the JSON parser rejects is the only unreadable case; pinned by `a config file that is not JSON, read by the configuration reader > is reported by the reader as ConfigFileNotJsonError, naming the file and repeating none of its text` |
| configFileNotJson.test.ts | a config file that is not JSON, read through cosmiconfig > is reported by the reader as ConfigFileNotJsonError, naming the file and repeating none of its text | reworded when cosmiconfig went; pinned by the same test under `a config file that is not JSON, read by the configuration reader` |
| configFileNotJson.test.ts | a config file that is not JSON, read through cosmiconfig > still reports a file that does not exist as absent, and a file that is empty as absent | reworded when cosmiconfig went; pinned by the same test under `a config file that is not JSON, read by the configuration reader` |
| configFileNotJson.test.ts | a config file that is not JSON, read through cosmiconfig > is reported by loadIdentity, which a launch, check and the statusline read an identity through | reworded when cosmiconfig went; pinned by the same test under `a config file that is not JSON, read by the configuration reader` |
| configFileNotJson.test.ts | a config file that is not JSON, read through cosmiconfig > is reported by collectCheckReport for the identity file it selects | reworded when cosmiconfig went; pinned by the same test under `a config file that is not JSON, read by the configuration reader` |
| configFileNotJson.test.ts | a config file that is not JSON, read through cosmiconfig > is reported by collectCheckReport for the global config it reads the cascade from | reworded when cosmiconfig went; pinned by the same test under `a config file that is not JSON, read by the configuration reader` |
| claudeShim.test.ts | claudeShim > claudeTargetFilename > names the target bare `claude`, not `claude.cjs`, for an npm install's dist/cli.cjs | reworded when the package became ES modules only, the bundle being `cli.mjs`; pinned by `claudeShim > claudeTargetFilename > names the target bare `claude`, not `claude.mjs`, for an npm install's dist/cli.mjs` |
| claudeShim.test.ts | claudeShim > enableClaudeShim > produces a bare `claude`, not `claude.cjs`, when enabling from an npm-style .cjs bundle | reworded when the package became ES modules only, the bundle being `cli.mjs`; pinned by `claudeShim > enableClaudeShim > produces a bare `claude`, not `claude.mjs`, when enabling from an npm-style .mjs bundle` |
| frontdoor/supervisor.test.ts | watchedInstallEntry > falls back to the own path when no sibling exists, the npm bundle's own layout, where dist/cli.cjs is itself the file an update replaces | reworded when the package became ES modules only, the bundle being `cli.mjs`; pinned by `watchedInstallEntry > falls back to the own path when no sibling exists, the npm bundle's own layout, where dist/cli.mjs is itself the file an update replaces` |
| conformance.repo.test.ts | the runner's size > stays within the cap on every runner file together | split when the wasm runners joined the directory: the cap holds each runner on its own, the corpus loader and the wasm runner; pinned by `the runners' size > keeps the runner that loads the corpus within the cap, on every file of it together` and `the runners' size > keeps the wasm runner within the cap, on every file of it together` |

## The deleted-test check

`scripts/deleted-tests.mts` is the `Deleted tests` job of `Required checks`, run on every pull request on both platforms the suite runs on (Linux and macOS), since a title built from the platform, a path or another value that differs between them is unaccounted on one of them and only a run there sees it. It lists the suite at the base of the pull request and at its head with vitest's own listing, and fails for each test the base has and the head lacks that is not accounted for. Each deleted test needs its own account: a case that came from it (its `from` names the file and title) and that the TypeScript runner runs (a case marked `skip: ts` never runs in the suite whose test was deleted, so it accounts for nothing), or a row of the dropped table. Accounts are counted per deleted test: all the cases that came from one test are one account together, however many there are, and each dropped row is one more, so deleting two tests that share a title needs a case and a row, or two rows. Each side is listed twice, and a test whose title differs between the two listings of one commit fails as an `unstable title` naming it, and is not also reported as deleted: the unstable title is the defect, and the check does not normalise the title (normalising a number out of it would let two different tests collapse into one). Run locally: `node scripts/deleted-tests.mts --base <revision>`.

What the check proves is that the deleted test is claimed, not that the claim is true: a case whose `from` names a test says it came from that test, and the check cannot tell whether the case asserts as much as the test did. That is the reviewer's to check, case by case, against the deleted test. Two tests that share a title in a file in scope fail the guard, since one row or case could not tell them apart.

## Nothing real in the corpus

The corpus is public. No case holds a credential, a token, an account or organisation identifier, a session identifier, a host name or a personal detail, and anything copied from a real run is replaced first by a made-up value of the same shape. `sh scripts/rust.sh xtask corpus scrub-check`, the `conformance-scrub` job of CI, searches every file under this directory for what such a value looks like. It knows shapes and not values, so a name it has no shape for is for the author and the reviewer to keep out: a person's name, an account's name, and a host name that does not end in one of the suffixes below (`my-laptop`, a machine name on its own).

It reads what the files mean and what they spell. A JSON file is parsed, so a value written with `\u` escapes is found as the text it stands for, and every string and every object key is scanned; the raw lines are scanned as well, so a value that a duplicate key hides from the parse is still found at its line. These forms are decoded and scanned: the bytes of a `base64` file body (one level, and again as JSON when they parse), the units of a `codeUnits` array, percent-encoded text, and the `startsWith` and `contains` fragments of a message expectation joined in order as the one running text a loader reads. The members of `$object` and `$number` wrappers are plain strings and arrays and are walked as they are. These are not decoded: a second layer of base64, base64 held as plain text or in a `codeUnits` array, and any compression. A `base64` body that starts with a compression header is refused, and so is a case whose kind has no registered decoder (a file under `fixtures/` is never run as a case and is exempt from this one rule), so a recorded HTTP body may not enter the corpus until the scan decodes the encodings such bodies use. A test lists the forms `case.schema.json` defines and fails when it gains one the scan does not handle. A problem names the class, the file and where in it (a JSON pointer, or the line for a file that is not JSON or that the parse does not account for) and never the text found.

A value of these classes passes only in the form a scrubber writes: a filler of `FAKE` followed by digits and the letter `A`, the signature `ZmFrZQ` followed by `A` padding, the UUID namespace `00000000-0000-4000-8000-`, a hexadecimal id of sixteen zeros first, a MAC address that is all zeros, all ones or in the documentation range, an IPv6 address in `2001:db8::/32` or loopback, an id whose filler is digits only, `example.com`, `example.org`, loopback and `192.0.2.0/24`. The list below is generated from the check's table of classes (`sh scripts/rust.sh xtask corpus scrub-classes`) and a test fails when they differ.

<!-- scrub-classes:start -->
- `anthropic-key`: an Anthropic key (the `sk-ant-` prefix) whose filler is not the made-up form (never an exception)
- `api-key`: an `sk-` or `sk-proj-` key of 20 or more characters whose filler is not the made-up form (never an exception)
- `github-token`: a GitHub token (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_` or `github_pat_` with its filler) (never an exception)
- `aws-key-id`: an AWS access key id (`AKIA` or `ASIA` and 16 upper-case letters or digits) (never an exception)
- `jwt`: a JWT whose signature is not the made-up form (never an exception)
- `bearer-token`: a bearer value in any case that is not the made-up form (never an exception)
- `basic-auth`: a `Basic` authorisation value that decodes to a user and password (never an exception)
- `cookie-value`: the value of any pair of a `Cookie` header, and of a session cookie named anywhere (never an exception)
- `private-key`: a PEM or OpenSSH private key, by its header line or its base64 body (never an exception)
- `uuid`: a UUID outside the made-up namespace (never an exception)
- `prefixed-id`: an id with a known prefix (`cse_`, `session_`, `env_`, `msg_`, `req_`, `toolu_`, `srvtoolu_`, `org_`, `user_`, `acct_`, `account_`, `worker_`) whose filler is not made-up (never an exception)
- `hex-id`: 32 or 64 hexadecimal digits not starting with sixteen zeros (never an exception)
- `google-token`: a Google OAuth access token (`ya29.`) or refresh token (`1//`) with its filler (never an exception)
- `vendor-token`: a Slack (`xoxb-`, `xoxa-`, `xoxp-`, `xoxr-`, `xoxs-`), npm (`npm_`), GitLab (`glpat-`) or Stripe (`sk_live_`, `rk_live_`, `sk_test_`, `rk_test_`) token with its filler (never an exception)
- `credential-parameter`: the value of an `x-api-key`, `x-auth-token` or `api-key` header, of an `Authorization: token` header, or of an `access_token`, `refresh_token`, `id_token`, `auth_token`, `api_key`, `apikey` or `client_secret` parameter (never an exception)
- `email`: an email address, or a URL with userinfo, outside `example.com` and `example.org` (an exception may be recorded)
- `ipv4-address`: an IPv4 address outside loopback and 192.0.2.0/24 (an exception may be recorded)
- `ipv6-address`: an IPv6 address outside loopback and 2001:db8::/32 (an exception may be recorded)
- `mac-address`: a MAC address that is not all zeros, all ones or in the documentation range (an exception may be recorded)
- `home-path`: a path under a home directory (`/Users/`, `/home/`, `/root/` or `C:\Users\`) (an exception may be recorded)
- `host-name`: a host name ending `.local`, `.lan`, `.internal`, `.localdomain`, `.home.arpa` or `.ts.net` (an exception may be recorded)
- `ssh-target`: the `user@host` an `ssh` command names, outside `example.com` and `example.org` (an exception may be recorded)
<!-- scrub-classes:end -->

A deliberate exception is an entry of `scrub-allow.json`, `{ "class", "file", "pointer", "sha256", "reason" }`, bound to one class, one file, one location in it and the SHA-256 of the exact text found, so a value that changes, moves or appears a second time is a new finding, and the file holds a digest and never a value. A class marked "never an exception" cannot be named at all. `sh scripts/rust.sh xtask corpus scrub-suggest` prints the entries the current findings of an allowable class would need, to be given a reason. An entry nothing matches fails the check, and the allow file is scanned like every other file.

## Adding a case

Add it to the file for the test file it belongs to, with a fresh `id`, update `manifest.json`, and run the corpus (`pnpm test` runs the TypeScript runner). When a behaviour changes on purpose, change the case in the same commit as the code. A module whose tests have moved into the corpus takes its new tests as cases, not as unit tests.
