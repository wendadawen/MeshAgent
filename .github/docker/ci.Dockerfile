# MeshAgent CI 后端全检预建基础镜像：
# 预装 mold、Linux Tauri 原生壳依赖、procps、锁定版 Rust 工具链（含 rustfmt / clippy）与 cargo-nextest，
# 消除每次 CI 重复 apt-get（25s–200s）与 rustup 下载开销。

FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential \
      ca-certificates \
      curl \
      git \
      libappindicator3-dev \
      librsvg2-dev \
      libssl-dev \
      libwebkit2gtk-4.1-dev \
      mold \
      patchelf \
      pkg-config \
      procps \
      python3 \
      tzdata \
    && rm -rf /var/lib/apt/lists/*

# 安装锁定版 Rust 工具链（单一真源取自仓库根目录 rust-toolchain.toml）
COPY rust-toolchain.toml /tmp/rust-toolchain.toml
RUN set -eux; \
    channel=$(awk -F'"' '/^[[:space:]]*channel[[:space:]]*=/{print $2; exit}' /tmp/rust-toolchain.toml); \
    test -n "$channel"; \
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain "$channel" --component rustfmt,clippy; \
    rm -f /tmp/rust-toolchain.toml; \
    chmod -R a+rwX "$RUSTUP_HOME" "$CARGO_HOME"

# 安装预编译 cargo-nextest，加速工作区多核并发测试执行
RUN set -eux; \
    curl --proto '=https' --tlsv1.2 -fsSL https://get.nexte.st/latest/linux \
      | tar -xz -C /usr/local/bin; \
    chmod 0755 /usr/local/bin/cargo-nextest; \
    cargo nextest --version

# 创建非 root 构建用户（UID 1001 对齐 GitHub runner），确保 0o444/0o555 只读权限安全测试真实生效
RUN set -eux; \
    id -u 1001 >/dev/null 2>&1 || useradd -m -u 1001 -s /bin/bash ci; \
    mkdir -p /home/ci/.cargo && chown -R 1001:1001 /home/ci
