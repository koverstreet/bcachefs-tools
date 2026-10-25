# Copr "make srpm" build: Copr's rpm build has no network, so the SRPM
# carries the vendored tarball the spec's non-OBS branch expects.
outdir ?= .

# Copr passes spec=<...> too, but there's only one spec here; not trusting
# what it passes (path, directory or empty) is simpler than handling each.
specfile := bcachefs-tools.spec

# Copr's clone may come without tags, which the version is derived from.
upstream := https://evilpiepirate.org/git/bcachefs-tools.git

.PHONY: srpm
srpm:
	set -e; \
	need=; for c in git cargo zstd tar; do command -v $$c >/dev/null || need="$$need $$c"; done; \
	[ -z "$$need" ] || dnf -y install $$need; \
	top=$$(pwd); \
	describe() { git -c safe.directory="$$top" -c core.abbrev=12 describe --dirty 2>/dev/null; }; \
	desc=$$(describe) || for url in origin $(upstream); do \
		unshallow=; [ "$$(git rev-parse --is-shallow-repository)" = true ] && unshallow=--unshallow; \
		git fetch -q --tags --force $$unshallow $$url && desc=$$(describe) && break; \
	done; \
	[ -n "$$desc" ] || { echo "srpm: git describe finds no tags, even after fetching them" >&2; exit 1; }; \
	vr=$$(scripts/rpm-version "$$desc"); set -- $$vr; ver=$$1; rel=$$2; \
	work=$$(mktemp -d); \
	mkdir -p "$$work/sources" "$(outdir)"; \
	git -c safe.directory="$$top" archive --prefix="bcachefs-tools-$$ver/" HEAD | tar -x -C "$$work"; \
	cd "$$work/bcachefs-tools-$$ver"; \
	cargo vendor --locked >> .cargo/config.toml; \
	cd "$$work"; \
	tar -I 'zstd -19 -T0' -cf "sources/bcachefs-tools-vendored-$$ver.tar.zst" "bcachefs-tools-$$ver"; \
	cd "$$top"; \
	{ printf '%%global _version %s\n%%global _release %s\n' "$$ver" "$$rel"; cat "$(specfile)"; } > "$$work/bcachefs-tools.spec"; \
	rpmbuild -bs --define "_topdir $$work/rpm" --define "_sourcedir $$work/sources" \
		--define "_srcrpmdir $(abspath $(outdir))" "$$work/bcachefs-tools.spec"
