# 提交到 DBX 官方插件商店

依据 [DBX 官方文档：开发和提交 DBX 插件](https://dbxio.com/cn/docs/plugin-development)
与 [`t8y2/dbx-store`](https://github.com/t8y2/dbx-store) 的 `CONTRIBUTING.md` 整理。

## 一、三个仓库的分工

| 内容 | 去哪里 |
|---|---|
| 插件源码、Rust sidecar、测试、发布工作流 | **本仓库** `caizong10/dbx-plugin-rdp` |
| 上架登记（候选版本、产物 URL、哈希） | [`t8y2/dbx-store`](https://github.com/t8y2/dbx-store)，向 `main` 提 PR |
| DBX 宿主 / SDK / CLI / manifest schema | [`t8y2/dbx`](https://github.com/t8y2/dbx)，仅改平台时才提 PR |

不要把插件源码提交给 `dbx-store`，也不要向 `t8y2/dbx` 提插件本身的 PR。

## 二、当前状态

| 项 | 状态 |
|---|---|
| 源码公开 | 已完成 |
| 已上架版本 | `0.2.4`、`0.2.7`、`0.2.8` |
| 自动同步登记 | 未登记（`automation/plugin-sources.json` 中没有本仓库） |
| 待发布版本 | `0.2.9` |
| 本次提交方式 | 手动提交 `candidates/io.github.caizong10.rdp.json` |

本仓库尚未加入 `dbx-store` 的自动同步列表，因此每个版本都需要手动提交候选文件。
如果后续被登记为 `autoUpdate: true`，则只需发布带 `release-candidates.json` 的
Release，同步工作流会自动创建候选 PR。

## 三、更新已上架版本（本次 0.2.9 的流程）

1. **递增版本号**：`manifest.json`、`package.json`、`backend/Cargo.toml` 与
   `backend/Cargo.lock` 中的根包版本必须一致，且不能复用已上架版本。
2. **推送源码 Tag**：`git tag v0.2.9 && git push origin v0.2.9`。
   工作流在四个运行器上构建未签名候选包，并把 `.dbxp` 附加到该 Tag 的 Release。
3. **取实际字节**：从 Release 下载四个未签名 `.dbxp`，逐个计算 `sha256` 与
   `size`（不能复用旧版本或凭记忆填写）。

   ```bash
   sha256sum io.github.caizong10.rdp-0.2.9-<target>.dbxp
   stat -c%s io.github.caizong10.rdp-0.2.9-<target>.dbxp
   ```

4. **提交候选文件**：Fork `t8y2/dbx-store`，基于 `main` 只新增
   `candidates/io.github.caizong10.rdp.json`。已上架插件无需再次提交
   `publishers/caizong10.json`。
5. **填写 PR 模板**：说明 capabilities、permissions、网络访问与原生 sidecar
   行为。本插件会建立任意 TCP/TLS 出站连接并在本地运行原生进程，必须写清楚。
6. **等待签名**：CI 会保持红色并提示
   `open candidate(s) awaiting DBX Store signing`，这是预期状态。
7. **维护者签名合并**：签名工作流校验字节、签名并回写 `plugins/*.json` 与
   `catalog/index.json`；CI 转绿后由维护者合并。

## 四、候选文件模板

`candidates/io.github.caizong10.rdp.json`：

```json
{
  "schemaVersion": 1,
  "id": "io.github.caizong10.rdp",
  "publisher": "caizong10",
  "version": "0.2.9",
  "name": "RDP Remote Desktop",
  "description": "Open Windows remote desktops inside DBX with a native Rust (IronRDP) sidecar.",
  "icon": "https://raw.githubusercontent.com/caizong10/dbx-plugin-rdp/v0.2.9/assets/plugin.svg",
  "tags": ["rdp", "remote-desktop", "windows"],
  "permissions": ["host.workbench", "host.events", "host.binary"],
  "source": "https://github.com/caizong10/dbx-plugin-rdp/tree/v0.2.9",
  "homepage": "https://github.com/caizong10/dbx-plugin-rdp",
  "license": "Apache-2.0",
  "releaseNotes": "Fix multi-server frame stalls and make resolution/scale changes a single atomic apply; default 1920x1080 at 150%; enable RemoteFX to cut bandwidth; per-session streaming and input routing so concurrent servers do not block each other; live latency badge.",
  "localizations": {
    "zh-CN": {
      "name": "RDP 远程桌面",
      "description": "在 DBX 工作台内打开 Windows 远程桌面，由原生 Rust（IronRDP）sidecar 驱动。"
    }
  },
  "targets": [
    {
      "target": "windows-x64",
      "url": "https://github.com/caizong10/dbx-plugin-rdp/releases/download/v0.2.9/io.github.caizong10.rdp-0.2.9-windows-x64.dbxp",
      "sha256": "<64 hex chars>",
      "size": 0
    },
    {
      "target": "linux-x64",
      "url": "https://github.com/caizong10/dbx-plugin-rdp/releases/download/v0.2.9/io.github.caizong10.rdp-0.2.9-linux-x64.dbxp",
      "sha256": "<64 hex chars>",
      "size": 0
    },
    {
      "target": "darwin-x64",
      "url": "https://github.com/caizong10/dbx-plugin-rdp/releases/download/v0.2.9/io.github.caizong10.rdp-0.2.9-darwin-x64.dbxp",
      "sha256": "<64 hex chars>",
      "size": 0
    },
    {
      "target": "darwin-arm64",
      "url": "https://github.com/caizong10/dbx-plugin-rdp/releases/download/v0.2.9/io.github.caizong10.rdp-0.2.9-darwin-arm64.dbxp",
      "sha256": "<64 hex chars>",
      "size": 0
    }
  ]
}
```

`sha256`、`size` 必须与 Release 中的未签名 `.dbxp` 实际字节一致，且来自同一份
文件；签名工作流会逐字节校验。

## 五、会被直接拒签的硬性约束

- `sha256` / `size` 必须与未签名候选包的实际字节完全一致。
- 候选包内 `manifest.json` 的 `id`、`version`、`publisher` 必须与候选元数据
  逐字一致。
- URL 必须是 HTTPS，且不能指向 `t8y2/dbx-store` 的 release。
- 已上架或已撤销的版本不能重复提交；Release 资产不可覆盖。
- `verified` 字段由维护者设置，提交内容里不要写 `true`。
- 绝不手工编辑 `plugins/*.json` 与 `catalog/index.json`，它们由签名工作流产生。
- PR 里不要带插件源码目录、`.dbxp` 二进制、签名私钥或任何 token。

## 六、提交前自检清单

- [ ] 仓库公开，且 tag 对应的提交与 Release 产物一致
- [ ] Release 里的 `.dbxp` 是**未签名**候选包，四个 target 齐全
- [ ] 包内 `manifest.json` 的 id / version / publisher 与候选元数据一致
- [ ] `source` 指向该版本的 tag（不是分支）
- [ ] `icon` 用 HTTPS 且指向该 tag 的固定资源
- [ ] `permissions` 与 `manifest.json` 完全一致（最小权限）
- [ ] PR 模板里写清原生 sidecar 与网络访问行为
