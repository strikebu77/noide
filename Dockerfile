# syntax=docker/dockerfile:1

FROM rust:1.94-slim-trixie

# Install development tools
RUN apt-get update && apt-get install -y --no-install-recommends \
  less \
  git \
  procps \
  sudo \
  fzf \
  zsh \
  man-db \
  unzip \
  gnupg2 \
  gh \
  iproute2 \
  dnsutils \
  jq \
  nano \
  vim \
  curl \
  ca-certificates \
  wget \
  && apt-get clean && rm -rf /var/lib/apt/lists/*

# Rust tooling (pre-built binaries)
RUN curl -L --proto '=https' --tlsv1.2 -sSf \
      https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.sh | bash && \
    cargo binstall --no-confirm sccache cargo-watch

ARG USERNAME=dev
RUN useradd -m -s /bin/zsh $USERNAME

# Persist shell history
RUN mkdir /commandhistory \
  && touch /commandhistory/.zsh_history \
  && chown -R $USERNAME /commandhistory

# Create workspace and config directories
RUN mkdir -p /workspace /home/dev/.claude && \
  chown -R dev:dev /workspace /home/dev/.claude

WORKDIR /workspace

USER dev

ENV SHELL=/bin/zsh \
    EDITOR=nano \
    VISUAL=nano

ENV PATH="/home/dev/.local/bin:/usr/local/cargo/bin:$PATH" \
    RUSTC_WRAPPER=sccache \
    SCCACHE_DIR=/sccache

# Zsh + Powerlevel10k
ARG ZSH_IN_DOCKER_VERSION=1.2.1
RUN sh -c "$(wget -O- https://github.com/deluan/zsh-in-docker/releases/download/v${ZSH_IN_DOCKER_VERSION}/zsh-in-docker.sh)" -- \
  -p git \
  -p fzf \
  -a "source /usr/share/doc/fzf/examples/key-bindings.zsh" \
  -a "source /usr/share/doc/fzf/examples/completion.zsh" \
  -a "export HISTFILE=/commandhistory/.zsh_history" \
  -x

# Install Claude Code
RUN curl -fsSL https://claude.ai/install.sh | bash
