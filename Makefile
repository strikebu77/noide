IMAGE := noide
RUN := docker run -it --init --rm \
	--hostname noide-dev \
	--env TZ=$(shell cat /etc/timezone 2>/dev/null || echo UTC) \
	--env CLAUDE_CONFIG_DIR=/home/dev/.claude \
	-v .:/workspace \
	-v noide-claude-config:/home/dev/.claude \
	-v noide-zsh-history:/commandhistory \
	-v noide-sccache:/sccache \
	$(IMAGE)

.PHONY: build dev shell run install uninstall reset

build:
	docker build -t $(IMAGE) .

dev: build
	$(RUN) zsh -c "claude install 2>/dev/null; cargo watch -x run"

shell: build
	$(RUN) zsh -lc "claude install 2>/dev/null; exec zsh"

run: build
	$(RUN) cargo run --release

install:
	cargo install --locked --path .

uninstall:
	cargo uninstall noide

reset:
	docker rmi -f $(IMAGE)
	docker volume rm -f noide-claude-config noide-zsh-history noide-sccache
