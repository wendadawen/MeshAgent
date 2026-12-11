// QuickJS WASM 内执行画布逻辑，主线程仅接收声明式组件树。

import {
  newQuickJSWASMModuleFromVariant,
  type QuickJSContext,
  type QuickJSRuntime,
} from "quickjs-emscripten-core";
import releaseVariant from "@jitl/quickjs-wasmfile-release-sync";
import { transform } from "sucrase";
import runtimeSource from "./runtime.js?raw";
import type { CanvasReply, CanvasRequest } from "./types";

const scope = globalThis as unknown as {
  postMessage(message: CanvasReply): void;
  addEventListener(type: "message", handler: (event: MessageEvent<CanvasRequest>) => void): void;
};
let runtime: QuickJSRuntime | undefined;
let context: QuickJSContext | undefined;
let deadline = 0;

function dispose() {
  context?.dispose();
  runtime?.dispose();
  context = undefined;
  runtime = undefined;
}

function evaluate(code: string, readResult = false): string {
  if (!context) throw new Error("画布尚未初始化");
  deadline = Date.now() + 2000;
  const result = context.evalCode(code, "canvas-preview.js");
  if (result.error) {
    const detail: unknown = context.dump(result.error);
    result.error.dispose();
    const message =
      detail && typeof detail === "object" && "message" in detail ? detail.message : detail;
    throw new Error(String(message ?? "画布执行失败").slice(0, 400));
  }
  try {
    return readResult ? context.getString(result.value) : "";
  } finally {
    result.value.dispose();
  }
}

async function handle(request: CanvasRequest) {
  if (request.type === "load") {
    dispose();
    if (request.source.length > 1_000_000) throw new Error("画布源文件超出预览上限");
    const module = await newQuickJSWASMModuleFromVariant(releaseVariant);
    runtime = module.newRuntime();
    runtime.setMemoryLimit(64 * 1024 * 1024);
    runtime.setMaxStackSize(1024 * 1024);
    runtime.setInterruptHandler(() => Date.now() >= deadline);
    context = runtime.newContext();
    evaluate(runtimeSource);
    const compiled = transform(request.source, {
      filePath: "preview.canvas.tsx",
      transforms: ["typescript", "jsx", "imports"],
      jsxRuntime: "classic",
    }).code;
    evaluate(compiled);
    if (request.data.length > 16_000_000 || request.localState.length > 262_144) {
      throw new Error("画布数据超出预览上限");
    }
    scope.postMessage({
      type: "render",
      payload: evaluate(
        `meshCanvasStart(${JSON.stringify(request.theme)}, ${JSON.stringify(request.data)}, ${JSON.stringify(request.localState)})`,
        true,
      ),
      interaction: false,
    });
  } else if (request.type === "theme") {
    scope.postMessage({
      type: "render",
      payload: evaluate(`meshCanvasTheme(${JSON.stringify(request.theme)})`, true),
      interaction: false,
    });
  } else {
    scope.postMessage({
      type: "render",
      payload: evaluate(
        `meshCanvasEvent(${JSON.stringify(request.id)}, ${JSON.stringify(request.value)})`,
        true,
      ),
      interaction: request.userAction,
    });
  }
}

let queue = Promise.resolve();
scope.addEventListener("message", (event) => {
  queue = queue
    .then(() => handle(event.data))
    .catch((err: unknown) => {
      dispose();
      scope.postMessage({
        type: "error",
        message: err instanceof Error ? err.message : String(err),
      });
    });
});
