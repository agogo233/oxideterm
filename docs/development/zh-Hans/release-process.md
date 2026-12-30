# 发布流程

[English](../release-process.md)

本页供准备原生发布的维护者使用。未经明确要求，贡献者不应创建发布标签或触发发布工作流。

## 准备

1. 获得「GUI 构建已成功运行、可以发布」的明确批准。该批准即发布门禁。
2. 从最新的 `main` 开始，工作区干净。决定版本是否可用前先获取标签。
3. 选择一个受支持渠道及其确切的版本/标签形式：

   | 渠道 | 版本 | 标签 | 发布说明 |
   | --- | --- | --- | --- |
   | Stable | `X.Y.Z` | `vX.Y.Z` | `stable-changelog.md` |
   | Beta | `X.Y.Z-beta.N` | `vX.Y.Z-beta.N` | `beta-changelog.md` |
   | GPUI preview | `X.Y.Z-gpui-preview.N` | `gpui-vX.Y.Z-gpui-preview.N` | `gpui-preview-changelog.md` |

4. 用仓库辅助脚本确定变更日志范围，不要只看提交标题：

   ```sh
   python3 .agents/skills/oxideterm-release/scripts/release_context.py \
     --repo . --channel <channel> --version <version>
   ```

5. 审阅该范围内的实际改动，更新 [`.github/release-notes/`](../../../.github/release-notes/) 下所选渠道的发布说明。每条以 `## <version>` 开头，并按组合脚本期望的顺序包含对应的 `### 中文` 与 `### English` 块。
6. 不写文件地验证目标版本：

   ```sh
   python3 scripts/release/bump_version.py <version> --dry-run
   ```

7. 用 `scripts/release/bump_version.py <version>` 应用版本更新；它会更新工作区版本和锁文件，不要手工编辑这些输出。README 徽章自动显示最新 GitHub Release，无需改版本。
8. 用 `.github/scripts/compose_release_notes.py` 把发布正文组合到临时文件，核对渠道、语言块顺序、版本小节和稳定版下载链接。
9. 审阅完整发布差异，只暂存预期的发布文件。在已验证的提交上创建附注标签之前，先提交并推送发布准备。

## 发布

Windows x64 便携包由 `.github/workflows/windows-x64-portable.yml` 构建。它打包所选提交、校验包内容，并把便携目录作为工作流产物上传；它不会创建 GitHub Release。

标签本身不发布。推送附注标签后，显式触发打包工作流：

```sh
gh workflow run windows-x64-portable.yml \
  --repo <owner/repo> \
  --ref main
```

运行成功后，下载产物、生成校验和清单，并显式发布 Release：

```sh
gh run download <run-id> --repo <owner/repo> --name OxideTerm-windows-x64-portable --dir dist/portable
gh release create <tag> dist/portable/* sha256sums.txt \
  --repo <owner/repo> \
  --title "OxideTerm <version>" \
  --notes-file <composed-release-notes>
```

## 故障边界


- 先区分编译、打包、二进制校验和上传失败，再改代码。
- 打包修复必须存在于新触发所用的提交中。对旧提交重跑任务不会带上后续修复。
- 如果标签意外存在，先比对它的附注对象和最终指向的提交与预期发布提交是否一致，然后停下来。
- 如果打包触发在 GitHub Release 创建前被取消，且标签仍指向预期提交，保持标签不变，重新触发打包。
- 移动已有标签需要明确授权，并对已记录的附注标签对象做 force-with-lease 更新。不要为抄近路删除远程标签。
- 如果 GitHub Release 已存在、或发布资产可能已到达用户，保持标签不变，改发下一个补丁版本。
- 如果已完成的打包运行产生了产物、但 Release 上传不完整，重新构建包并用 `gh release upload --clobber` 替换资产。构建失败不产生任何产物，应先修构建再重新触发工作流。


## 验证与恢复

- 确认已发布的标签、发布说明、校验和以及全部预期资产。
- 稳定版、Beta 和 GPUI 预览渠道的说明保持分离，不要把预览版当作稳定版发布。
- 如需重建发布，先检查现有标签和发布资产，再做任何破坏性 GitHub 操作。

已经到达用户的版本，优先发新补丁版而不是改标签。仅在获准修复尚未发布的同版本问题时，才使用恢复路径。

具体打包实现位于 [`scripts/release/`](../../../scripts/release/) 和 [`.github/workflows/windows-x64-portable.yml`](../../../.github/workflows/windows-x64-portable.yml)。本指南与工作流行为不一致时，以这些文件为准。
