// @vitest-environment node
// 使用实际 QuickJS 与 TSX 编译链验证画布状态、事件、数据文件和主题。
import releaseVariant from "@jitl/quickjs-wasmfile-release-sync";
import { newQuickJSWASMModuleFromVariant } from "quickjs-emscripten-core";
import { transform } from "sucrase";
import { describe, expect, it } from "vitest";
import runtimeSource from "../src/views/workspace/canvas/runtime.js?raw";
import {
  eventId,
  isCanvasNode,
  parseCanvasReply,
  recordOf,
} from "../src/views/workspace/canvas/types";

function findNode(value: unknown, type: string): Record<string, unknown> {
  if (isCanvasNode(value)) {
    if (value.type === type) return value.props;
    return findNode(value.props.children, type);
  }
  if (Array.isArray(value)) {
    for (const child of value) {
      const found = findNode(child, type);
      if (Object.keys(found).length) return found;
    }
  }
  return {};
}

describe("画布虚拟机", () => {
  it("加载配套数据、保留交互状态并使用稳定的回调编号", async () => {
    const module = await newQuickJSWASMModuleFromVariant(releaseVariant);
    const context = module.newContext();
    try {
      const evaluate = (source: string) => {
        const value = context.unwrapResult(context.evalCode(source));
        try {
          return context.dump(value) as unknown;
        } finally {
          value.dispose();
        }
      };
      evaluate(runtimeSource);
      const code = transform(
        `import { Stack, Select, Text, Toggle, useCanvasState, useState, useHostTheme } from "cursor/canvas";
         export default function Example() {
           const [model,setModel] = useCanvasState("model","A");
           const [enabled,setEnabled] = useState(false);
           const theme = useHostTheme();
           return <Stack><Select value={model} options={[{value:"A",label:"A"},{value:"B",label:"B"}]} onChange={setModel}/>
             <Toggle checked={enabled} onChange={setEnabled}/><Text>{model + ":" + Number(enabled) + ":" + theme.kind}</Text></Stack>;
         }`,
        {
          filePath: "example.canvas.tsx",
          transforms: ["typescript", "jsx", "imports"],
          jsxRuntime: "classic",
        },
      ).code;
      evaluate(code);
      const payload = (code: string) => parseCanvasReply(String(evaluate(code)));
      const initial = payload('meshCanvasStart("light", "{\\"model\\":\\"B\\"}", "{}")');
      const selectProps = findNode(initial.tree, "Select");
      expect(selectProps.value).toBe("B");
      const select = eventId(selectProps.onChange);
      const toggle = eventId(findNode(initial.tree, "Toggle").onChange);
      expect(select).toBeTruthy();
      expect(toggle).toBeTruthy();
      const updated = payload(`meshCanvasEvent(${JSON.stringify(select)}, "A")`);
      expect(findNode(updated.tree, "Select").value).toBe("A");
      expect(eventId(findNode(updated.tree, "Toggle").onChange)).toBe(toggle);
      expect(recordOf(JSON.parse(updated.state))).toEqual({ model: "A" });
      const switched = payload(`meshCanvasEvent(${JSON.stringify(toggle)}, true)`);
      expect(findNode(switched.tree, "Text").children).toBe("A:1:light");
      const themed = payload('meshCanvasTheme("dark")');
      expect(findNode(themed.tree, "Text").children).toBe("A:1:dark");
    } finally {
      context.dispose();
    }
  });
});
