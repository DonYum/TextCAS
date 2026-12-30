# TextCAS 设计讨论与技术选型

本文档整理了 **TextCAS（Text Content-Addressed Store）** 的初始设计设想、架构评估、关键工程边界、技术栈选型与待确认问题，作为进入 v0.1 原型开发前的对齐基线。

---

## 1. 背景与定位

在文档协作、项目治理与 AI 智能体系统中，**文本版本管理**会反复出现在多个场景：

- 知识库文档与规范手册
- 项目目标与原则（如 `GOALS` / `PRINCIPLES` 宪章）
- 已对齐决策摘要与架构例外账本
- Agent 长期记忆、提示词/技能模板与运行草稿快照
- 大体量或高写频的文本产物

这些场景的共同特点是：
1. **需要版本历史与审计**：谁在什么时候因何修改、支持查看任意历史版本、两版 Diff 对比与一键回滚；
2. **大多不需要 Git 式的代码分支/合并流**：任一时刻通常只需要一份当前生效版，避免跨仓库同步与分支漂移；
3. **跨业务强复用**：不应为每种业务对象重复造一套版本表、回滚逻辑和 Diff 视图，而应抽成独立可复用模块。

---

## 2. 核心设计设想

### 2.1 原始构想：内联短段 + 哈希引用 + 递归分块

每个版本对应一份版本文件，由**原文短段**和**内容哈希引用**混合组成（概念示意）：

```text
1. 是否应该有统一入口？放概览里？
<<3324b119791196463aed7b77e50426cb>>
1.1 背景
<<2bff7363dbbc9fdd6e11ef99c1abc361>>
<<aceb0ee249c7269a60997d6ed1d4022a>>

1.2 详情
<<fc1c65dbb3b37aba3f85f80998355b10>>

综上，方案通过。
```

本质上，这是一套 **内容寻址分块存储（Content-Addressed Chunking）+ 短段内联优化（类似 Small String Optimization）+ 递归 Merkle 树** 结构：

- **读版本**：读取该版本的清单，按引用批量拉取对应内容块并按序拼接即可还原完整文本；
- **写版本**：按逻辑段落（或分块策略）切分，短段直接内联写入清单，长段计算内容哈希并落入不可变内容块存储（相同块自动复用）；
- **大文本优化**：当单个段落或整体文档过大时，支持递归分块（哈希可指向子清单），形成树状结构；
- **存储解耦**：底层可落在数据库（DB）或文本/对象存储中。

### 2.2 统一命名建议

文档系统中「锚（Anchor）」通常指标题定位或批注挂载点，为避免歧义，模块内部建议采用以下三件套命名：

| 概念 | 建议命名 | 说明 |
| --- | --- | --- |
| 每个版本对应的骨架文件 | **Manifest（版本清单）** | 有序记录本版本的内联片段与块引用 |
| 指向某段文字的哈希占位 | **Chunk Ref（块引用）** | 携带算法、哈希值与块类型（叶子块 / 子清单） |
| 哈希对应的不可变文本段落 | **Chunk / Blob（内容块）** | 按内容寻址的不可变存储单元 |

---

## 3. 架构评估与关键工程权衡

### 3.1 核心优势：两阶段并发 Diff

相比“加载完两个版本全文再做 Diff”，这套结构有一个更强的加速点：

1. **第一阶段（Manifest 级比对）**：直接比较两个版本的 Manifest 序列。**在第 4.3 节的内容寻址假设下，签名一致的块视为未修改，连原文都无需从存储加载，直接整段跳过**；
2. **第二阶段（变动块并发细粒度 Diff）**：仅加载发生增删改的少数配对内容块，并发计算行级/词级 Diff。

对于百段长文档仅修改一两段的常见场景，I/O 与 CPU 均从 $O(\text{全文})$ 降为 $O(\text{变动段})$。

### 3.2 落地前必须规避的 4 个工程坑

#### 坑 1：Manifest 必须结构化，避免将 `<<hash>>` 混入纯文本

如果在纯文本中直接用 `<<hash>>` 作为占位符，一旦正文自身包含类似字符串（技术文档、示例代码、甚至讨论文本本身），会引发定界符冲突、转义复杂度，甚至存在**文本注入伪造块引用**的安全隐患。

**建议方案**：Manifest 存为结构化数组（例如 JSON / CBOR），并区分叶子块与递归子清单：

```json
{
  "schema": 1,
  "hash_alg": "sha256",
  "entries": [
    { "type": "inline", "text": "1.1 背景\n" },
    { "type": "chunk", "hash": "2bff7363...", "size": 612 },
    { "type": "tree",  "hash": "aceb0ee2...", "size": 65536 }
  ]
}
```

结构化 Manifest 零转义、零注入风险，解析更快，且天然适合一次收集全部待加载哈希做批量并发读取。

#### 坑 2：多租户隔离与垃圾回收（GC）

- **租户隔离（安全边界）**：内容块池不可无作用域地全站裸共享（否则可能通过哈希探测推断其他租户/私有文档中是否存在某段内容）。块存储键应绑定作用域（如 `(scope_id, hash)`），或在校验层严格限制跨作用域读取。
- **删除与垃圾回收**：多个版本共享同一不可变块时，删除单个对象或过期版本不能直接删除块。若需要物理回收空间，需采用**引用计数**或**后台标记-清扫（Mark-and-Sweep GC）**。

#### 坑 3：全文检索与“当前版本”读取

分块后，数据库无法直接对内容块拼装结果做全文索引或 `ILIKE` 查询。

**标准做法**：上层业务保留「当前最新生效版本」的一份完整明文（服务高频读取与全文检索），历史快照、审计、Diff 与回滚全部交给 TextCAS。

#### 坑 4：按体量分阶段演进存储（避免早期过度工程）

对于常规 5–20 KB 的 Markdown 文档，100 个整文版本经数据库压缩后仅 200–300 KB；分块去重和递归树在**单篇大文本（百 KB / MB 级）**或**高频自动快照（数千/数万版本）**场景下收益才显著放大。

因此，**接口与模块边界应从第一天抽干净，底层存储引擎做成可插拔（Pluggable Store）**：
- 上层始终只面对统一 API（`SaveVersion` / `GetVersion` / `ListVersions` / `Diff` / `Restore`）；
- 底层可在「整文快照存储」与「分块 CAS / 递归树存储」之间平滑切换，甚至按对象大小阈值自动决定内联或分块（短文本整体内联，天然退化为整文，零额外开销）。

---

## 4. 技术栈选择

### 4.1 核心语言对比与拍板结论

结合 TextCAS 的核心定位——**独立通用内核、面向多端与多语言复用（CLI + 独立服务 + 未来浏览器 WASM / Python Agent / Node.js 绑定）**——各候选语言对比如下：

| 语言 | 优势 | 短板 | 适用定位 |
| --- | --- | --- | --- |
| **Rust（推荐首选，主内核）** | UTF-8 零拷贝切片（`&str`）与强类型 `enum` 天然契合 Manifest / Diff AST 建模；无 GC 抖动，适合 MB 级大文本与高频快照的并发分块/Diff；文本/存储生态极度契合（`pulldown-cmark`、`similar`/`imara-diff`、`blake3`、`fastcdc`、`zstd`）；**采用 Sans-I/O 纯核心后，可一套代码覆盖 CLI、独立服务、小体积 WASM（无 GC 运行时）、Python（PyO3）与 Node（napi-rs）绑定** | 异步存储层与生命周期上手门槛高于 Go；若 Go 后端需要同进程与业务表共享数据库本地事务（如 pgx v5 的 `pgx.Tx`），Rust 无法直接零成本内嵌——独立服务或 Sidecar 自行写库无法加入调用方的本地事务，需要原子提交时必须由遵循同规范的 Go 适配层使用业务方传入的同一事务写入 | **独立通用核心引擎（CLI / 独立服务 / WASM / 多语言绑定）** |
| **Go（按需轻量适配）** | 并发与数据库/网络 I/O 编写平直、研发门槛低；在 Go 业务后端中可原生 `import` 零 FFI 开销，直接接收 `pgx.Tx`（或 `*sql.Tx`）与业务表同事务写入 | WASM 产物体积大且携带完整 GC 运行时；通过 CGO 暴露给 Python/Node/C 需嵌整套 Go Runtime，跨语言嵌入受限；高级 Diff / FastCDC 生态弱于 Rust | **Go 业务侧按需补充的轻量同事务读写适配层** |
| **TypeScript / Node.js** | 前端、Electron 桌面端与 Node 全栈直接共享类型，原型最快 | 大文本并发 Diff、压缩与长驻服务端内存表现不如 Rust/Go；非 JS 后端难以复用 | **优先消费 Rust 编译的 WASM / `napi-rs` 产物；纯 TS 仅作极轻场景备选** |

> **已拍板路线（BEIY-132）**：**先定语言无关的 `spec/` 规范，主内核采用 Rust（Sans-I/O 纯核心 + 独立异步存储/服务层），必要时按同一套规范补轻量 Go 读写适配**。
> - **`spec/` 先行**：把 Manifest/Chunk 的 JSON Schema、规范化哈希计算规则与跨语言黄金测试向量（golden test vectors）固化在 `spec/` 中，作为唯一格式事实来源；
> - **Rust 主内核（Sans-I/O 分层）**：核心 crate `textcas-core` 保持纯同步、零 I/O、零 `tokio`，既把 Rust 在异步生命周期上的工程复杂度隔绝在存储层之外，又让同一份核心代码可直接编译为 CLI、独立服务、WASM 与 Python/Node 绑定；
> - **按需补轻量 Go 适配**：当且仅当上游 Go 后端存在“与业务表同进程共享 PostgreSQL 本地事务”的硬需求时，在 `adapters/go/` 基于同一套 `spec/` 补齐最小读写适配，使用业务方传入的同一事务（`pgx.Tx` / `*sql.Tx`）原子写入。**未来 Go 适配的跨语言互通验收要求**：须跑通 `spec/vectors/` 全部黄金测试向量，并补齐 Rust/Go 双向互读与 PostgreSQL 同事务集成实测（黄金测试向量仅覆盖已有样例；当前仅完成 Rust 侧 v0.1，尚无 Go 互读或 PostgreSQL 同事务实测）。

### 4.2 存储引擎选型（通过 `Store` 接口解耦）

在 Sans-I/O 分层下，纯核心 `textcas-core` **不依赖**任何存储接口；两个异步存储抽象接口 `ManifestStore`（版本元数据与清单）与 `ChunkStore`（不可变内容块）定义在存储层 `crates/textcas-store/src/traits.rs` 中，由服务编排层 `TextCas`（`crates/textcas-store/src/service.rs`）按需拉取元数据与变动块后传入纯核心计算，各具体存储后端在 Rust 存储层通过 Cargo feature flag 按需启用：

| 存储后端 | 定位 | 特点 |
| --- | --- | --- |
| **PostgreSQL**（生产首选） | 服务端多租户生产环境 | 事务强一致、`JSONB` 存 Manifest、支持按 `scope_id` 天然隔离、自带 TOAST/LZ4 压缩、可与业务表同库备份（Rust 侧可用 `sqlx`；Go 业务若需同事务写入可配合轻量 Go 适配） |
| **SQLite**（单机/嵌入式首选） | 本地 CLI、桌面端、单测与轻量部署 | 单文件零外部依赖，开箱即用（`rusqlite` / `sqlx`） |
| **本地文件系统（FS）** | 纯文本/文件存储诉求 | 类似 Git `.objects/ab/cdef...` 分级目录存不可变块，易于离线检查与迁移 |
| **S3 兼容对象存储（二阶段可选）** | 海量历史与大块归档 | 元数据与 Manifest 留 DB，大块（zstd 压缩）沉到 S3/MinIO/OSS，减轻数据库体积与备份压力（可借助 `object_store` 统一抽象） |

### 4.3 关键算法与基础件选型

- **内容哈希**：默认 **`SHA-256`**（`sha2`，抗碰撞安全、跨语言生态通用）；Manifest 中显式记录 `hash_alg` 字段，后续可平滑扩展 **`BLAKE3`**（`blake3`，SIMD 加速）。
- **切块策略（Chunking）**：
  - 默认采用 **语义/段落切分**（基于 `pulldown-cmark` / `comrak` 的精确字节偏移零拷贝切片，按 Markdown 块边界：标题、围栏代码块、列表块、空行分段），保证改动尽量局部化、Diff 结果贴合人类阅读直觉；
  - **短段内联阈值**：如 `< 256 bytes`（可配置）直接 `inline` 写进 Manifest，不单独建块；
  - **递归大块切分**：单段超过阈值（如 `> 16 KB` 或 `> 32 KB`）时，再按行或内容定义分块（`fastcdc`）拆成子 Manifest（`type: "tree"`）。
- **压缩**：`ChunkStore` 层可选透明 **`zstd`** 压缩（对 Markdown/JSON 文本压缩率高、解压极快），对上层完全无感。
- **两阶段 Diff（Sans-I/O 解耦）**：
  1. **Manifest 层（纯计算）**：`textcas-core` 基于内容签名（inline 文本哈希或 chunk hash）做序列对齐（Myers / Patience / Histogram，参考 `similar` / `imara-diff`），同签名直接跳过，并产出待拉取的变动块哈希集合；
  2. **变动段层（并发拉块 + 并行细粒度 Diff）**：上层存储并发批量拉取变更区间内配对块的原文，再交回 `textcas-core`（可借助 `rayon` 并行）计算行级/词级 Diff，输出结构化 Hunk 供 CLI 终端着色或 Web/WASM 前端渲染。

#### 内容寻址的工程假设（Schema 1）

TextCAS 接受完整 SHA-256 偶然碰撞的极低风险。同一作用域内，一个 `(scope_id, hash)` 只对应一份不可变字节。树节点的摘要对应规范编码，全文判等使用 `(hash_alg, total_bytes, content_hash)`。具体规则见[协议中的内容标识假设](../spec/README.md#content-identity-assumption)。

这个取舍让存储层每个键只保留一份内容，无需第二套摘要或为同键的多份内容分配编号。Diff 可以跳过未变化的块和子树，无需为了排除碰撞额外取块。若真的发生碰撞，可能复用错误内容或漏掉一次修改，因此空 Diff 不能替代完整性校验。

作用域隔离、复用前校验、UTF-8、长度、树结构和全文摘要检查仍须保留。若已发现同一键对应的原始字节不同，应按完整性错误处理，拒绝复用。

### 4.4 建议的最小模块划分（Cargo Workspace + Sans-I/O）

```text
textcas/                              # Cargo Workspace
├── spec/                             # 语言无关规范：Manifest & Chunk JSON Schema + 跨语言黄金测试向量
├── crates/
│   ├── textcas-core/                 # 纯同步、零 I/O 核心（chunker / manifest / diff / verify），直出 WASM/FFI
│   ├── textcas-store/                # 异步存储抽象（ManifestStore / ChunkStore）与可插拔后端（memory / sqlite / postgres / fs / s3）
│   ├── textcas-cli/                  # 单二进制 CLI（save / get / diff / restore / verify / bench）
│   ├── textcas-server/               # 可选轻量独立 HTTP/gRPC 服务（axum / tonic）
│   └── textcas-bindings/             # 二阶段按需扩展：wasm / python (PyO3) / node (napi-rs)
├── adapters/
│   └── go/                           # 按需扩展：遵循 spec/ 的轻量 Go 读写适配（用于 Go 后端同事务集成）
└── docs/
    └── design-discussion.md
```

---

## 5. v0.1 已拍板边界与实现约束（BEIY-133）

1. **交付范围与存储后端**：v0.1 交付 `spec/` + `textcas-core` + `textcas-store`（`memory` / `sqlite` / `fs`）+ `textcas-cli`，形成完整可运行的单机闭环；PostgreSQL 后端、独立服务及 Go 适配层留待后续阶段按需扩展。
2. **首批目标场景与分块深度**：以常规文本（5–50 KB 文档/宪章/决策账本）为主，v0.1 实现单层 `inline + chunk`（默认 Markdown 语义段落切分、`inline_threshold = 256` 字节），在 `spec/manifest.schema.json` 与 `ManifestEntry::Tree` 中预留递归树类型字段。
3. **版本拓扑模型**：纯线性版本（`v1 → v2 → v3` + 任意历史版本恢复为新版本并记录 `restored_from`）；Manifest 元数据同步落盘并预留可选 `parent_version` 字段，未来扩展草稿/提案分支无需破坏格式。
4. **删除与生命周期策略**：按不可变审计账本设计（历史版本只增不删），v0.1 不做单版本物理回收与块 GC。
5. **租户隔离与工具链约束**：
   - `ChunkStore` 从 v0.1 起全接口强制绑定 `(scope_id, hash)` 作用域隔离键（SQLite `PRIMARY KEY (scope_id, hash)`、FS 按 `sha256(scope_id)` 分目录隔离、Memory 按 `(scope_id, hash)` 建键），不提供裸哈希全局查询；
   - Workspace 与依赖版本兼容 `rustc 1.75.0`（MSRV `1.75`）。
