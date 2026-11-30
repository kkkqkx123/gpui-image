# 剩余缺口设计方案

> **实施状态（2026-11）**：第一、二、四、五节的方案已全部实施，第三节
> 部分实施（组件淡入已落地，`Attachment` / `Avatar` 内核迁移属宿主仓库
> `gpui-component`，本仓库不做）。已实现功能的权威清单见
> `../features.md`；本文保留为设计依据与历史记录，文中的“现状”段落描述的是
> **实施前**的状态。

承接《gpui-native-gap-analysis.md》（位于 `docs/`）。该文档说明了本 crate 对
GPUI 原生实现填补了哪些缺口；本文针对填补之后**仍然存在**的功能缺口，
逐项给出设计方案。按优先级排序。

## 一、EXIF 方向自动矫正（`auto_orient` 空壳）

### 现状

`ImageBuffer::auto_orient` 目前是 passthrough，对应测试
`test_auto_orient_is_currently_a_passthrough`。EXIF 方向读取未实现。
对"显示手机照片"这一最常见场景，这是唯一会造成"已处理"错觉的 API。

### 方案

1. 引入轻量 EXIF 解析（`kamadak-exif` 的纯解析部分，或先手写 TIFF
   头 + `Orientation` tag 0x0112 的最小解析器，避免拖入完整依赖）。
2. `decode` 时把读取到的 orientation 存入 `ImageBuffer`（私有字段，
   默认 `1`），`auto_orient` 按下表做有损变换的等价组合：

   | EXIF 值 | 变换 |
   | --- | --- |
   | 1 | 无 |
   | 2 | 水平翻转 |
   | 3 | 旋转 180° |
   | 4 | 垂直翻转 |
   | 5 | 转置（旋转 90° + 水平翻转） |
   | 6 | 旋转 90° |
   | 7 | 转置 + 垂直翻转 |
   | 8 | 旋转 270° |

3. `auto_orient` 执行后清零 orientation，重复调用幂等。
4. 若解码器本身已按像素方向返回（如部分 WebP），标记 orientation=1。

### 验收

用带各方向 tag 的样例图断言 `auto_orient` 后 `(width, height)` 与首行
像素方向；`auto_orient` 两次调用结果逐字节一致。原 passthrough 测试
删除。

> **实施说明**：已实施。选了手写最小解析器方案（未引入 `kamadak-exif`，
> 零新增依赖），只覆盖 JPEG APP1 与 TIFF 两个入口；PNG / WebP 内嵌
> eXIf chunk 不解析。实际支持范围与限制以 `../features.md` 第三节为准。
> 测试改为合成 APP1 段与大端 TIFF 样例断言方向值与幂等。

## 二、`ImageCache` 的淘汰与上限

### 现状

`HashMap<String, ImageSource>` 无淘汰、无内存上限。用于缩略图够用，
用于图片列表会无界增长。

### 方案

保持"纯数据、不依赖 `App`"的边界不变，升级为带容量上限的 LRU：

1. 内部改为 `LinkedHashMap`（`lru` crate）或 `HashMap` + intrusive
   双向链表，`new(capacity)` 指定上限，`Default` 取 128 条。
2. `get` 命中即前移；`get_or_insert` 淘汰最久未用项。
3. 新增 `total_bytes()`：遍历 `ImageSource::Image` 载荷累计字节数，
   供应用层展示/断言；暂不做按字节的驱逐（复杂度高，先按条目数）。
4. **不**引入异步加载策略：加载仍是调用方职责，与现有注释保持一致。
   异步取图属于未来的 `ImageLoader`，见第四节。

### 验收

容量 2 的缓存插入第 3 项后，第 1 项 `get` 返回 `None`；命中会改变
淘汰顺序；`total_bytes` 对已知字节的条目求和正确。

> **实施说明**：已实施，但未引入 `lru` crate——用 `HashMap` + 单调
> 时间戳（`clock` / `last_used`）实现 LRU，容量默认 128，构造入口为
> `ImageCache::with_capacity`。一处签名调整：`get` 从 `&self` 改为
> `&mut self`（命中需刷新最近使用记录）。`total_bytes` 已加，按条目数
> 淘汰（未做按字节驱逐），与原方案一致。

## 三、展示组件与现有特化组件的去重

### 现状

`component::Image` 与 `Attachment`、`Avatar` 的渲染骨架（占位槽居中、
`img().size_full().object_fit(...)`）存在结构性重复，但三者语义不同。

### 方案

短期不做合并（公开 API 兼容优先，且 `Image` 已发布 0.1）。演进路线：

1. `Attachment` / `Avatar` 的渲染内核逐步改用 `Image`（或共享一个
   `pub(crate)` 渲染助手），行为不变。
2. `Image` 补齐与特化组件一致的能力：可选 `ImageSource` 变化的淡入
   （GPUI 动画，挂 `Styled` 自行决定），这是唯一值得加的行为项；
   不加圆角/边框等默认视觉。
3. 若第 1 步后 `Image` 仍无第二个使用者，则维持现状不动，不强行抽象。

### 验收

`Attachment` / `Avatar` 现有测试全部通过且无视觉回归；`Image` 公开
API 只增不改。

> **实施说明**：部分实施。第 2 步的淡入已落地为 `Image::fade_in(bool)`
> （默认关闭，200ms 线性一次性动画，元素 id 由位图 id 派生，故新的管线
> 输出会重新触发淡入）；未加任何默认圆角/边框。第 1 步**未做且无法在本
> 仓库做**——`Attachment` / `Avatar` 属已发布的 `gpui-component`，且反向
> 依赖会成环，需在宿主仓库 `crates/component` 另行处理。

## 四、异步解码与加载（远期）

### 现状与缺口

大图 `decode` + `thumbnail` 是毫秒到百毫秒级操作，在 `render` 里同步
执行会掉帧。当前 crate 未提供任何异步入口。

### 方案

1. 新增 `bridge::ImageLoader`：基于 GPUI 的 `AsyncApp` / background
   executor，`load(key, fetcher)` 返回可订阅的 `ImageSource`；
   fetcher 是 `FnOnce() -> Future<Result<EncodedImage>>`，解码在
   `spawn_blocking` 完成，主线程只做 `image_source` 构造。
2. 完成前 `component::Image` 通过 placeholder 展示加载态；
   `ImageLoader` 以第二节升级后的 LRU 为结果缓存。
3. 本项仅在出现真实的图片列表/查看器需求时实施，避免为 demo 引入
   executor 复杂度。

> 细化实施见同目录《image-loader-design.md》。原设想中“返回可订阅的
> `ImageSource`”“`AsyncApp` 与 background executor 并列”等机制经评审
> 不可行，已由该文档的修订设计（主线程 `Entity` 加后台任务三段式、
> 四态快照、粘性失败与显式重试）取代；本节仅保留目标陈述。
>
> **实施说明**：已实施，但**以《image-loader-design.md》的修订设计为准**，
> 本节的机制描述（尤其“返回可订阅的 `ImageSource`”与 `spawn_blocking`）
> 不再是实施依据。

## 五、格式承诺与 feature 对齐

### 现状

README/文档声称支持 7 种编码格式，但：`encode` 对 SVG 直接报错
（passthrough only）；AVIF 依赖 `image` 的外部编码器，部分平台构建
不出；TIFF 未在默认 feature 中。

### 方案

1. `EncodedFormat` 按能力拆分：`EncodableFormat`（可编码集合：PNG/
   JPEG/BMP/GIF/（条件）TIFF/（条件）AVIF）与 `DecodableFormat`
   全集分开，SVG 仅存在于 `DecodableFormat` 的 passthrough 路径。
   以类型系统把"SVG 不能编码"从运行时错误上移到编译期。
2. AVIF：在 `image` 0.25 的实际能力验证通过前，从 `all-formats`
   移到独立 feature 并在文档标注"取决于平台编码器可用性"。
3. README 的格式矩阵按 feature 逐一验证后重写（含编/解码方向）。

> **实施说明**：已实施。`EncodableFormat` 已引入（PNG / JPEG / GIF /
> WebP / BMP / TIFF），`encode` / `to_encoded` 改收该类型，"SVG 不可
> 编码"上移到编译期，原运行时 `UnsupportedFormat("svg")` 分支随之删除。
> **与方案的偏离**：AVIF 完全**不进入** `EncodableFormat`（原方案设想为
> "（条件）AVIF"）——经查 GPUI 的 `ImageFormat` 枚举没有 AVIF 变体，
> 编码出的 AVIF 永远无法进入渲染桥，故 `avif` feature 收敛为 image-core
> 的纯解码能力，并从 `all-formats` 移出。README / README_zh 已补格式矩阵。

## 六、实施顺序

| 阶段 | 内容 | 风险 | 状态 |
| --- | --- | --- | --- |
| 1 | EXIF `auto_orient`（第一节） | 低，纯 core 层 | 已实施 |
| 2 | LRU 化 `ImageCache` + `total_bytes`（第二节） | 低，API 兼容 | 已实施 |
| 3 | 格式承诺收敛（第五节 1、2 步） | 中，动公开类型 | 已实施（AVIF 范围收敛，见第五节偏离说明） |
| 4 | 组件去重（第三节） | 中，跨组件回归 | 部分实施：淡入已落地；内核迁移需改宿主 `gpui-component`，本仓库外 |
| 5 | `ImageLoader`（第四节） | 高，仅在需求出现后启动 | 已实施，按《image-loader-design.md》修订设计 |

第二、三节改动均在 `gpui-image` 独立仓库内完成；涉及公开 API 的
（第五节）按 CONTRIBUTING.md 在 PR 描述中列出 `## Public API`。
