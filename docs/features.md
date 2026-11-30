# 功能清单

本文档列出 `gpui-image` **当前已实现**的功能，作为对外承诺的事实来源。
对上游 GPUI 缺口的填补说明见同目录 `gpui-native-gap-analysis.md`；历史设计
方案见 `plan/`。上述文档与本文冲突时以本文为准。

## 一、crate 分层

| 路径 | 内容 | GPUI 依赖 |
| --- | --- | --- |
| `gpui-image-core` | 解码 / 编码 / 处理（纯逻辑，无 GPUI） | 无 |
| `gpui_image::bridge` | `ImageSource` 构造、LRU 缓存、异步加载 | 恰好一个 flavor |
| `gpui_image::component` | `Image` / `ImageFallback` 展示组件 | `component` feature |

GPUI flavor 二选一：`gpui-kit`（`gpui-pre`，默认）/ `gpui-fast`，
互斥由 `compile_error!` 强制。

## 二、核心处理（`gpui-image-core`）

### 解码

- `ImageBuffer::decode(&[u8])`：自动探测格式的完整解码，同时嗅探源字节的
  EXIF 方向。
- 格式按 Cargo feature 门控：默认 `png` / `jpeg` / `gif` / `webp` / `bmp`；
  `tiff`、`avif` 需显式启用；`all-formats` = 前六者（**不含 AVIF**，见第四节）。
- `ImageBuffer::from_rgba8(width, height, pixels)`：从裸 RGBA 像素构造，
  长度不符返回 `Error::InvalidPixels`。
- SVG 不经核心解码，以 `EncodedImage::passthrough` 直通给 GPUI 渲染。

### 变换（消费式 builder 链）

`resize`（精确尺寸 + 5 种重采样 filter，默认 `Lanczos3`）、`crop`
（越界自动裁剪，全越界时保持原图）、`rotate`（90/180/270 顺时针）、
`flip`（水平/垂直）、`filter`（blur / unsharp / brightness / contrast /
hue_rotate / grayscale / invert）、`thumbnail`（保持宽高比约束最长边）、
`auto_orient`（见第三节）。

### 编码

- `ImageBuffer::encode(EncodableFormat)` → `Vec<u8>`；
  `to_encoded` → `EncodedImage`。
- `EncodableFormat` = PNG / JPEG / GIF / WebP / BMP / TIFF。**类型系统层面
  不存在 SVG 与 AVIF 编码**：SVG 是桥接直通格式；GPUI 没有 AVIF 的
  `ImageFormat`，编码结果无法进入渲染桥。
- GIF 编码只写首帧。

## 三、EXIF 支持（当前范围）

**只支持 EXIF `Orientation`（tag `0x0112`）一项，且是刻意最小化的实现**，
不是完整 EXIF 库。明确说明如下，避免后续误用：

### 已实现

1. **来源范围**：仅从 **JPEG 的 APP1 `Exif\0\0` 段** 和 **TIFF 文件本身**
   读取方向；PNG / WebP / GIF / BMP 的 eXIf chunk 或扩展元数据 **不读取**
   （这些格式返回方向 1）。
2. **解析面**：只读 IFD0 中类型为 `SHORT`、计数为 1 的 Orientation 条目；
   兼容大小端 TIFF 头（`II` / `MM`）。支持 EXIF 方向值 1–8 的全部变换：

   | 值 | 施加的变换 |
   | --- | --- |
   | 1 | 无 |
   | 2 | 水平翻转 |
   | 3 | 旋转 180° |
   | 4 | 垂直翻转 |
   | 5 | 旋转 90° + 水平翻转（转置） |
   | 6 | 旋转 90° |
   | 7 | 旋转 90° + 垂直翻转（反对角转置） |
   | 8 | 旋转 270° |

3. **时机**：`ImageBuffer::decode` 把方向记录进私有字段；`auto_orient()`
   才实际施加像素变换，并把记录清零，因此**重复调用幂等**。未调用
   `auto_orient()` 时，像素保持解码器给出的原始方向。
4. **健壮性**：任何结构异常（截断、非 42 魔数、IFD 偏移越界、值不在
   1–8）都按“无方向信息”处理，不会报错、不会 panic。

### 未实现（不要依赖）

- 不读取或暴露任何其他 EXIF 字段（GPS、拍摄时间、镜头、缩略图等）。
- 不支持 EXIF 的 IFD1 / Exif 子 IFD 遍历，也不提供写入或保留元数据：
  `encode` 输出的 PNG/JPEG **不含任何 EXIF**。
- 不支持 XMP、ICC profile。
- 方向信息在 `decode` 之后不再跟随后续 `rotate` / `flip` 更新——它只描述
  源字节的原始声明。
- PNG / WebP 内嵌的 eXIf chunk 不解析。

## 四、GPUI 渲染桥（`gpui_image::bridge`）

- `still_image(bytes, format)`：把已编码字节包装成 `ImageSource::Image`，
  每次调用分配进程唯一 id（GPUI 纹理缓存按 id 键控）。
- `image_source(EncodedImage)` / `gpui_format(EncodedFormat)`：管线输出
  → `img()` 可用来源，格式一一映射。
- `ImageCache`：**LRU** 内存缓存。`new()` 默认容量 128，`with_capacity`
  自定义；`get` 需 `&mut self`（命中即刷新最近使用）；`get_or_insert`
  仅做记忆化，加载策略仍由调用方决定；`insert` 超容量时淘汰最久未用；
  `total_bytes()` 汇总 `ImageSource::Image` 载荷字节数。淘汰只按条目数，
  不按字节。
- `LoadRequest`：**执行器无关的纯处理描述**，字段为目标编码（默认 PNG）、
  最长边约束（默认无）、是否应用 EXIF 方向（默认 `true`，即手机照片
  场景的期望值）。`LoadRequest::process(bytes)` 完成“解码 → 方向矫正 →
  缩略 → 重编码”，无 GPUI 依赖，可在无窗口环境单测。
- `LoadError`：区分取数失败（`Fetch`）与处理失败（`Process`）。
- `LoadStatus`：四态快照 `Ready(ImageSource)` / `Pending` / `Failed(String)`
  / `Missing`，视图据此在位图、加载占位、失败兜底之间选择。
- `ImageLoader`：**主线程 `Entity` 状态**的异步加载器。
  `load(key, request, fetch, cx)` 在 `render` 中调用是幂等的：命中返回
  `Ready`，在途返回 `Pending` 且**不重复工**（去重以 key 为准，先到者胜），
  失败保持**粘滞**并直接返回 `Failed`，只有显式 `retry` 才重新取数——
  避免渲染循环变成请求风暴。取数与核心处理跑 `background_executor`，
  `ImageSource` 构造与缓存写回跑主线程（`ImageSource` 含非 `Send`
  闭包，无法越过后台边界），完成时 `notify` 观察者。在途 `Task` 由加载器
  持有，`cancel` / `remove` / `clear` 按 GPUI 的 drop-即取消语义回收，
  取消不驱逐已就绪数据。`begin_load` / `finish_load` 是外部驱动与单测用的
  同步推进钩子。结果缓存复用上述 `ImageCache`，失败不进缓存、不占容量。

## 五、展示组件（`gpui_image::component`）

- `Image`：通用图片元素。`src` / `object_fit`（默认 `Contain`）/
  `aspect_ratio` / `placeholder` / `has_source`；实现 `Sizable`
  （xs 24 / sm 32 / md 48 / lg 64，显式 `Styled` 尺寸优先）、
  `Styled`、`InteractiveElement`、`RenderOnce`。
- `fade_in(bool)`：**可选淡入**（默认关闭），200ms 线性一次性动画，走
  `AnimationExt`，自动尊重 `App::reduce_motion`；元素 id 由位图 id 派生，
  因此新的管线输出会触发一次新的淡入，静态来源只在挂载时淡入一次。
- 本身**不带**背景、边框、圆角等视觉，产品样式经 `Styled` 注入。
- `ImageFallback`：非样式的居中占位槽，内容由调用方提供（spinner / 图标 /
  首字母 / 失败兜底）。
- 与 `ImageLoader` 的集成**不改动组件**：视图每帧查询 `LoadStatus`，
  `Ready` 时设 `src`（可叠加淡入）、`Pending` 时给加载占位、`Failed` 时
  给失败兜底与重试入口。

## 六、工程与约束

- 独立仓库，经 `.gitmodules` 挂在宿主 `crates/gpui-image`，自带
  `[workspace]` 与 `Cargo.lock`，不修改 `gpui-base`。
- `gpui-pre` / `gpui-fast` pin 跟随最新已发布 GPUI Kit，
  `script/check-gpui-kit-pin.py` 在 CI 校验。
- 依赖：`image` 0.25（`default-features = false`，按 feature 开启）。
  EXIF 与 LRU 均为**手写最小实现，无额外依赖**。
- 双重解码开销（已知且刻意保留）：核心先解码处理再编码为 PNG，GPUI 侧
  再解码一次以生成纹理。这是为维持 core 层零 GPUI 依赖而接受的代价，
  缩略图量级下不预先优化。
- 非目标：网络/文件 IO、限流与优先级调度、TTL 与磁盘持久化、加载进度
  回调、图像裁剪交互 UI。
