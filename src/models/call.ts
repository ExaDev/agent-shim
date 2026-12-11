import { modelsCall } from "../wasm";

/** The text a model-name function returned, or a failure naming the function when it returned something else. */
export function textFrom(name: string, args: readonly unknown[]): string {
  const answer = modelsCall(name, args);
  if (typeof answer !== "string") {
    throw new Error(`the wasm binding returned a ${name} answer that is not text`);
  }
  return answer;
}

/** The text a model-name function returned, or undefined when it returned none (null). */
export function optionalTextFrom(name: string, args: readonly unknown[]): string | undefined {
  const answer = modelsCall(name, args);
  if (answer === null) {
    return undefined;
  }
  if (typeof answer !== "string") {
    throw new Error(`the wasm binding returned a ${name} answer that is neither text nor null`);
  }
  return answer;
}

/** The truth a model-name function returned, or a failure naming the function when it returned something else. */
export function flagFrom(name: string, args: readonly unknown[]): boolean {
  const answer = modelsCall(name, args);
  if (typeof answer !== "boolean") {
    throw new Error(`the wasm binding returned a ${name} answer that is not true or false`);
  }
  return answer;
}

/** The value a model-name function returned, for the caller to check. */
export function valueFrom(name: string, args: readonly unknown[]): unknown {
  return modelsCall(name, args);
}
