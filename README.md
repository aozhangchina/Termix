# Termix

Windows 上的 SSH / SFTP / FTP 工作台：一个真正的终端加一个远程文件面板，支持拖出下载、拖回上传与断点续传，登录密码使用本地密钥加密保存。

[下载最新版本](https://github.com/aozhangchina/Termix/releases/latest) · [帮助](https://aozhangchina.github.io/Termix/) · [隐私政策](docs/privacy-policy.md)

## 功能

- 真终端：Tab 补全、颜色、中文宽度与滚动；
- 远程文件面板：多选、框选、双击在线编辑（SFTP）；
- 拖出文件到资源管理器即下载，拖回即上传，支持断点续传；
- 连接管理，密码使用 AES-256-GCM 在本地加密保存；
- 同时支持明文 FTP。

## 构建

```powershell
cargo build --release --manifest-path termix-rs/Cargo.toml --workspace
```

安装包使用 NSIS 3.x 编译，脚本位于 `installer/Termix.nsi`。

## 代码签名

本项目的 Windows 发布包由 [SignPath Foundation](https://signpath.org/) 提供免费代码签名服务。所有发布二进制文件均由公开仓库的 GitHub Actions 从源码构建，再由 SignPath 对产物进行 Authenticode 签名。签名主体显示为 **SignPath Foundation**。

有关构建与签名政策，详见 [docs/code-signing-policy.md](docs/code-signing-policy.md)。

## 许可证

MIT，见 [LICENSE](LICENSE)。
