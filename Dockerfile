# syntax=docker/dockerfile:1
# lyzbot 评测镜像：多阶段构建（rust 编译 → 精简运行时 + python3 + 默认工具）
#   docker build -t lyzbot .
#   docker run --rm -e LYZBOT_API_KEY=sk-... lyzbot chat "reply with: ok"
# 详见 docs/evaluation.md

FROM rust:1-bookworm AS build
WORKDIR /src
# 先只拷依赖清单以利用层缓存（Cargo.lock 固定版本）
COPY Cargo.toml Cargo.lock ./
COPY build.rs ./
COPY src ./src
COPY web ./web
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends python3 ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -s /bin/sh agent

COPY --from=build /src/target/release/lyzbot /usr/local/bin/lyzbot
# Python 工具脚本 + JSON 模板（占位符 {PYTHON}/{LYZBOT_TOOLS} 在加载时展开，需同目录）
COPY tools/*.py /opt/lyzbot/tools/
COPY templates/tools/*.json /opt/lyzbot/tools/
COPY docker/entrypoint.sh /usr/local/bin/lyzbot-entrypoint
RUN chmod +x /usr/local/bin/lyzbot-entrypoint

USER agent
ENV HOME=/home/agent
WORKDIR /home/agent

ENTRYPOINT ["lyzbot-entrypoint"]
CMD ["--help"]
