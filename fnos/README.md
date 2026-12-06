# 飞牛打包与发布

- `main` 负责 NAS 上的启停、数据目录和启动检查。
- `build.mjs` 校验并打包 x86-64 与 ARM64 的 Linux 可执行文件。默认读取 `target/fnos/`，可用 `IPTV_BINARIES` 指定其他目录，用 `FNPACK` 指定打包工具。
- `smoke-test.sh` 在 Linux 上用当前架构的二进制验证启停、只读订阅、台标和管理员网关。可选参数为测试端口，默认 `18787`。
- `check-package.sh` 核对 FPK 中的可执行文件并在 `dist/` 生成 SHA-256 校验文件。
- `publish.sh` 由 GitHub Actions 调用，负责生成版本说明并发布 FPK 和校验文件。

[发布工作流](../.github/workflows/fnos-release.yml) 在两个架构都通过测试后才会打包。只改 README 或 `logo/` 的提交不会触发应用发版。
