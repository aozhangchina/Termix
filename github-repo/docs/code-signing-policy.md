# Termix 代码签名政策

本项目是公开开源项目，使用 SignPath Foundation 提供的免费代码签名服务。本政策说明谁能触发发布签名，以及签名材料如何保护。

## 角色与职责

| 角色 | 职责 |
| --- | --- |
| 维护者（Maintainer） | 审核 PR、打版本 tag、管理 GitHub 仓库、保管 SignPath API Token |
| 发布审批人（Release Approver） | 在 SignPath 中批准 `release-signing` 策略的签名请求；与维护者为同一人时，仍需逐次确认 |

所有维护者账号必须开启 GitHub 与 SignPath 双因素认证。

## 构建系统

- 签名前的全部 GitHub Actions job 必须运行在 **GitHub-hosted runner** 上；不使用自托管 runner。
- 源码来自本公开仓库的受保护 tag；构建过程由 `.github/workflows/release.yml` 定义并随仓库版本化。
- 提交签名请求前，未签名产物必须先作为 GitHub Actions workflow artifact 上传，使 SignPath 能校验来源。

## 签名范围与流程

1. 从 tag 构建 `Termix.exe`、`TermixSetup.exe`、`termix_shellext.dll`，上传为未签名 artifact。
2. 使用 SignPath 的 `binaries` artifact configuration 对这三个 PE 逐一进行 Authenticode 签名。
3. 用已签名的 PE 编译 NSIS 安装包。安装包脚本不包含内嵌卸载程序，因此包内所有 PE 均已签名。
4. 上传未签名安装包为 artifact，使用 SignPath 的 `installer` artifact configuration 对安装包外壳签名。
5. 校验所有产物签名状态为 `Valid` 后，发布到 GitHub Releases。

签名策略：

- `test-signing`：用于测试标签，不产生正式发布签名；
- `release-signing`：用于正式版本，必须人工批准。

## 密钥与凭据管理

- 签名私钥由 SignPath 管理，维护者无法导出，也不接触私钥。
- SignPath API Token 保存在 GitHub Actions secret `SIGNPATH_API_TOKEN`，不得写入代码、Issue、Release Notes 或聊天记录。
- SignPath organization ID、project slug、signing policy slug 保存在 GitHub Actions variables 中。
- 凭据疑似泄露时立即在 GitHub 与 SignPath 中吊销并轮换，检查近期 Release 产物签名。

## 变更控制

- 修改构建流程、artifact configuration 或签名策略必须通过 Pull Request 审核。
- 已发布的 Release 资产不允许替换；如需修复，发布新版本与新 tag。
