# gpui-image 对 GPUI 原生实现的缺口填补说明

本文档说明 `gpui-image` 当前实现了哪些功能，以及这些功能分别填补了 GPUI
原生实现的哪些缺口。它描述的是"本 crate 相对上游 GPUI 补了什么"，
不是本 crate 自身的待办清单。

## 一、功能总览

`gpui-image` 分为三层：

| 层 | 路径 | 内容 | GPUI 依赖 |
| --- | --- | --- | --- |
| 纯核心 | `crates/image-core` | 图像解码 / 编码 / 处理管线 | 无 |
| 渲染桥 | `src/bridge.rs` | `ImageSource` 构造与内存缓存 | 恰好一个 flavor |
| 展示组件 | `src/component.rs` | 通用 `Image` / `ImageFallback` | `component` feature |

GPUI flavor 通过 feature 二选一：`gpui-kit`（`gpui-pre` 类型，默认）或
`gpui-fast`，互斥关系由 `compile_error!` 强制。

## 二、缺口对照

### 2.1 运行时字节的显示路径（`bridge::still_image`）

**GPUI 原生现状**：`ImageSource` 提供 `Resource`（路径/URI）、`Archive`
（内嵌资源）和 `Image`（`gpui::platform::Image`）三种来源。前两者覆盖
"有位置可寻"的图片；对运行时拿到的动态字节（用户打开的文件、网络下载、
剪贴板粘贴、处理管线输出），没有便捷路径——必须手工构造
`ImageSource::Image`，并自行理解其 id 与纹理缓存机制的约定。

**填补方式**：`still_image(bytes, format)` 封装了进程唯一 id 的分配
（原子计数器），把已编码字节包装成 `img()` 可直接显示的
`ImageSource::Image`。文档明确约定：每次调用 mint 新 id，重复渲染同一段
字节应配合 `ImageCache` 使用，否则纹理缓存按设计必然未命中。

### 2.2 解码 / 编码（`core::ImageBuffer`）

**GPUI 原生现状**：`ImageFormat` 只是格式标签，解码发生在渲染端；
没有"给一段字节，告诉我尺寸 / 解码成像素"的应用层 API，也没有把
处理结果编码回字节的入口。

**填补方式**：`ImageBuffer::decode` 从任意字节探测并解码（PNG/JPEG/
GIF/WebP/BMP 默认启用，TIFF/AVIF 由 feature 门控）；`from_rgba8` 从
裸 RGBA 像素构造；`encode` / `to_encoded` 把像素编码回指定格式。
`EncodedFormat` 携带扩展名与 MIME 元数据；`EncodedImage::passthrough`
支持不解码直接转发（如 SVG 交给 GPUI 自行渲染）。

### 2.3 图像处理管线（`core::ImageBuffer` 变换链）

**GPUI 原生现状**：完全没有。GPUI 只负责渲染像素，不做任何变换。

**填补方式**：builder 风格的纯函数变换链——`resize`（三种重采样
filter）、`crop`（越界自动裁剪）、`rotate`、`flip`、`filter`
（blur / unsharp / brightness / contrast / hue_rotate）、`thumbnail`
（约束最长边）。全部在 core 层实现，不依赖 GPUI，可在无窗口环境测试。

### 2.4 管线输出到渲染的桥接（`bridge::image_source` + `ImageCache`）

**GPUI 原生现状**：处理结果（如缩略图）回渲染同样落在 2.1 的字节缺口上。

**填补方式**：`image_source(EncodedImage)` 把管线输出映射为格式正确的
`ImageSource`；`ImageCache` 提供 key → `ImageSource` 的内存记忆，
使昂贵的重编码（缩略图、滤镜结果）只算一次。缓存持有纯数据，
不依赖 `App`，加载策略（磁盘/网络/资产）留给调用方。

### 2.5 通用图片展示组件（`component::Image` / `ImageFallback`）

**GPUI 原生现状**：`img()` 是裸元素，无占位态、无宽高比声明、无尺寸
档位；`ObjectFit` 需要调用方自行与外层盒子组合。GPUI Kit 组件库中的
`Attachment`、`Avatar` 是两个特化场景，缺一个通用封装。

**填补方式**：`Image` 组件提供 `Sizable` 尺寸档位（xs–lg 默认边长，
`Styled` 显式尺寸可覆盖）、`object_fit`、`aspect_ratio`、`placeholder`
兜底槽；本身不带背景、边框、圆角等视觉，产品样式通过 `Styled` 注入，
与 `gpui-base` 的非样式根原则一致。`ImageFallback` 是非样式的居中
占位槽（加载 / 失败 / 空态由调用方填充内容）。

### 2.6 双 flavor 对齐（`gpui-pre` / `gpui-fast`）

**GPUI 原生现状**：上游只有一种 GPUI；GPUI Kit 生态存在两套发布快照，
类型同名不同包。

**填补方式**：bridge 与 component 通过重命名的 `extern crate` 抽象
flavor，feature 互斥 + 缺失均以 `compile_error!` 报错；
`script/check-gpui-kit-pin.py` 在 CI 校验 pin 与 GPUI Kit 发布对齐。

## 三、小结

按缺口的重要度排序：

1. **字节显示桥（2.1 / 2.4）**——最硬的缺口，任何"运行时拿到一张图"
   的场景都会撞上，且正确使用 id 纹理缓存不直观。
2. **解码 / 处理管线（2.2 / 2.3）**——GPUI 完全没有的能力，应用层
   （头像裁剪、附件缩略图、预览缩放）的真实需求。
3. **通用展示组件（2.5）**——`img()` 之上的便捷封装，价值真实但层最薄。
4. **双 flavor（2.6）**——GPUI Kit 生态特有的一致性问题。

以上是对上游 GPUI 缺口的填补说明。

当前**已实现功能的权威清单**见同目录 `features.md`（含 EXIF 支持范围的
明确边界）；填补过程中发现的各层自身缺口与设计方案，已迁移至
`plan/remaining-gaps-design.md` 与 `plan/image-loader-design.md`，
其中阶段 1–5 均已实施完毕，那两份文档保留为设计依据与历史记录。
