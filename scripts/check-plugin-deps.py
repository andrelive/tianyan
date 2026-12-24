#!/usr/bin/env python3
"""插件依赖铁律校验（ADR-049）。

规则：
1. `plugins/*/Cargo.toml` 的 `[dependencies]` 只允许依赖 `tianyan`（core）与
   `tianyan-provider-client`（provider 基底；仅 provider-llm / provider-embed 使用）；
2. 插件之间零互赖（`[dev-dependencies]` 例外：测试可用 storage-sqlite 等同构后端）；
3. `core/Cargo.toml` 不依赖任何插件；
4. `server/Cargo.toml` 不认识具体能力插件（tools-* / storage-* / policy-* / task-* / provider-*）。

为什么需要：这三条铁律是 ADR-049 拆包收益的全部来源，但此前只靠人肉——一次
「顺手加个依赖」就能让收益静默回吐（插件互赖会重新把整个依赖树拖进每次编译）。
"""

import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# 插件允许依赖的 tianyan-* 包（core 本身 + provider 基底）
#
# 注意 `tianyan-core` 是**包名**（crate 名是 `tianyan`）：插件里的写法是
# `tianyan = { path = "../../core", package = "tianyan-core" }`，因此两个名字都要放行。
ALLOWED_PLUGIN_DEPS = {"tianyan", "tianyan-core", "tianyan-provider-client"}

# `tianyan-provider-client` 是 provider 基底，**仅**这两个 provider 插件可用
# （其余插件不得直接依赖 provider 抽象，能力经 core 暴露）。
PROVIDER_CLIENT_PKG = "tianyan-provider-client"
ALLOWED_PROVIDER_CLIENT_PLUGINS = {"provider-llm", "provider-embed"}

# 「能力插件」的包前缀（core / server 都不得直接依赖）
CAPABILITY_PREFIXES = (
    "tianyan-tools-",
    "tianyan-storage-",
    "tianyan-task-",
    "tianyan-policy-",
    "tianyan-provider-",
)


def package_name(name: str, spec) -> str:
    """取依赖的真实包名（`{ package = "..." }` 形式取 package）。"""
    if isinstance(spec, dict) and "package" in spec:
        return str(spec["package"])
    return name


def main() -> int:
    errors: list[str] = []
    manifests = sorted((ROOT / "plugins").glob("*/Cargo.toml"))
    for manifest in manifests:
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        plugin_dir = manifest.parent.name
        for name, spec in data.get("dependencies", {}).items():
            pkg = package_name(name, spec)
            if pkg == PROVIDER_CLIENT_PKG and plugin_dir in ALLOWED_PROVIDER_CLIENT_PLUGINS:
                continue
            if pkg.startswith("tianyan-") and pkg not in ALLOWED_PLUGIN_DEPS:
                errors.append(
                    f"{manifest.relative_to(ROOT)}: [dependencies] 不允许依赖插件 {pkg}"
                    "（插件只依赖 core；测试同构后端请放 [dev-dependencies]）"
                )
            elif pkg == PROVIDER_CLIENT_PKG:
                errors.append(
                    f"{manifest.relative_to(ROOT)}: [dependencies] 不允许依赖 {PROVIDER_CLIENT_PKG}"
                    "（仅 provider-llm / provider-embed 可用）"
                )

    core = tomllib.loads((ROOT / "core" / "Cargo.toml").read_text(encoding="utf-8"))
    for name, spec in core.get("dependencies", {}).items():
        pkg = package_name(name, spec)
        if pkg.startswith(CAPABILITY_PREFIXES):
            errors.append(f"core/Cargo.toml: 内核不得依赖插件 {pkg}")

    server = tomllib.loads((ROOT / "server" / "Cargo.toml").read_text(encoding="utf-8"))
    for name, spec in server.get("dependencies", {}).items():
        pkg = package_name(name, spec)
        if pkg.startswith(CAPABILITY_PREFIXES):
            errors.append(f"server/Cargo.toml: server 不得依赖能力插件 {pkg}（装配在 assembly/app）")

    if errors:
        print("插件依赖铁律违规：")
        for err in errors:
            print("  -", err)
        return 1

    print(f"插件依赖铁律校验通过（{len(manifests)} 个插件）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
