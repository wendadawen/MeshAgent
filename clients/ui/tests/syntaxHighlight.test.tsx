// 全局语法高亮语言识别与方言高亮测试：覆盖 XPU/CUDA/HIP/CMake/Dockerfile/Protobuf/Shebang 与 Markdown 围栏块。

import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Markdown } from "../src/components/Markdown";
import { detectCodeLanguage, syntaxLowlight } from "../src/components/syntax";

describe("语法高亮语言识别与方言支持", () => {
  afterEach(cleanup);

  it("覆盖 XPU/CUDA/HIP/C++ 头文件、构建脚本、配置、Shebang 与未知核函数兜底", () => {
    expect(detectCodeLanguage("csrc/vector_add.xpu")).toBe("cpp");
    expect(detectCodeLanguage("csrc/flash_attn.cu")).toBe("cpp");
    expect(detectCodeLanguage("csrc/flash_attn.cuh")).toBe("cpp");
    expect(detectCodeLanguage("csrc/rocm_moe.hip")).toBe("cpp");
    expect(detectCodeLanguage("kernels/gemm.metal")).toBe("cpp");
    expect(detectCodeLanguage("include/cluster.h")).toBe("cpp");
    expect(detectCodeLanguage("CMakeLists.txt")).toBe("cmake");
    expect(detectCodeLanguage("docker/Dockerfile.xpu")).toBe("dockerfile");
    expect(detectCodeLanguage("Containerfile")).toBe("dockerfile");
    expect(detectCodeLanguage("api/service.proto")).toBe("protobuf");
    expect(detectCodeLanguage("shaders/blur.wgsl")).toBe("glsl");
    expect(detectCodeLanguage("ir/fusion.mlir")).toBe("llvm");
    expect(detectCodeLanguage("kernels/gemm.ptx")).toBe("x86asm");
    expect(detectCodeLanguage("Cargo.lock")).toBe("ini");
    expect(detectCodeLanguage(".env.local")).toBe("bash");
    expect(detectCodeLanguage("BUILD")).toBe("python");
    expect(detectCodeLanguage("BUILD.bazel")).toBe("python");
    expect(detectCodeLanguage("scripts/run", "#!/usr/bin/env python3\nprint(1)\n")).toBe("python");
    expect(detectCodeLanguage("scripts/build", "#!/bin/bash\necho ok\n")).toBe("bash");
    expect(detectCodeLanguage("kernels/custom.dcu", '#include "dcu/runtime.h"\n')).toBe("cpp");

    // 纯文本/日志不做误高亮
    expect(detectCodeLanguage("notes.txt", "#include <stdio.h>\n")).toBeNull();
    expect(detectCodeLanguage("train.log", "namespace fake {}\n")).toBeNull();
  });

  it("所有扩展语言与别名在 lowlight 中均可正常高亮不抛错", () => {
    for (const [lang, sample] of [
      ["xpu", "template <typename T> static __device__ void f() {}"],
      ["cuda", "__global__ void add(float* a) {}"],
      ["dockerfile", "FROM ubuntu:24.04\nRUN apt-get update"],
      ["cmake", "cmake_minimum_required(VERSION 3.24)"],
      ["protobuf", 'syntax = "proto3"; message Ping { string id = 1; }'],
      ["wgsl", "vec4 pos = vec4(1.0);"],
      ["mlir", "define i32 @main() { ret i32 0 }"],
      ["ptx", "mov eax, 1"],
      ["toml", '[package]\nname = "mesh"'],
    ] as const) {
      const tree = syntaxLowlight.highlight(lang, sample);
      expect(tree.children.length).toBeGreaterThan(0);
    }
  });

  it("Markdown 围栏代码块支持 xpu / dockerfile / cmake 等别名高亮，且 .xpu 路径可点击", () => {
    const md = [
      "查看 `csrc/xpu/vector_add.xpu:12`：",
      "",
      "```xpu",
      '#include "device/kernel.h"',
      "namespace demo_kernel {}",
      "```",
      "",
      "```dockerfile",
      "FROM python:3.12",
      "```",
    ].join("\n");
    const onOpenLink = vi.fn();
    const view = render(<Markdown text={md} onOpenLink={onOpenLink} />);
    expect(view.container.querySelector(".hljs-keyword")).not.toBeNull();
    expect(view.container.querySelector(".hljs-string")).not.toBeNull();
    const fileLink = view.getByRole("button", { name: /csrc\/xpu\/vector_add\.xpu:12/ });
    fireEvent.click(fileLink);
    expect(onOpenLink).toHaveBeenCalledWith("csrc/xpu/vector_add.xpu:12");
  });
});
