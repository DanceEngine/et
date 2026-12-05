# aelita-tool-search

动态工具发现、零锁多通道混合语义检索（BM25F + 词干 + CJK + 概念词簇 + 3-gram + 可选稠密向量 RRF）、三模式自适应延迟投影与内置元工具库。

## 内部依赖

- `aelita-tools`
- `aelita-types`

## 职责与模块

- **扁平连续 Arena BM25 索引与查询解析（`index` / `query`）**：`ArenaBm25SearchIndex` / `ToolSearchEngine` 绑定 `ToolRegistry::revision` 一次性构建紧凑连续倒排表，按字段位掩码（名称、搜索提示、Schema 属性、描述）计分并复用 `ToolSearchScratch` 消除查询期 per-doc 分配；`parse_query` 零拷贝解析精确选择（`select:...`）、`mcp__` 前缀筛选与必选/可选关键词查询并施加防 DoS 上限。
- **多语言与混合语义通道（`semantic`）**：提供英文 ASCII 词干提取、CJK 切分、停用词过滤、概念词簇扩展（`lookup_concepts`）、字符 3-gram 及可选稠密向量嵌入融合（`ToolEmbeddingProvider` / `DenseToolEmbeddings`）。
- **三模式自适应投影与 Delta 目录（`projection` / `delta`）**：`project_turn_tools` 按模型延迟能力（`None` / `AnthropicDeferLoading` / `ResponsesToolSearch`）零分配复用缓存槽位投影本轮可见工具；`build_deferred_catalog_delta` 通过 FNV-1a 指纹比对生成受 4 KiB 预算约束的延迟命名空间增量 `<system-reminder>`，并提供压缩后重注（`on_compacted_tools`）。
- **内置元工具与参数纠偏（`meta_tools` / `coercion`）**：提供 `tool_search`（`ToolSearchTool`）与 `use_tool`（`UseTool`）两个元工具及只读 `ToolSearchService`，并在代理调用外部/动态工具时按 JSON Schema 递归纠偏误字符串化入参（`coerce_arguments_by_schema`）。
