# ext4-extract-rs

高性能 ext4 镜像分解（提取）器，输出与 [Eeems/python-ext4](https://github.com/Eeems/python-ext4) **逐字节一致**。

用 Rust 编写，为"Android 系统镜像 = 海量小文件 + 若干大文件"这一典型负载做了深度 IO 优化：
顺序化读取调度、跨文件读合并、大小文件双通道、全并行提取。

```
用法: ext4-extract [OPTIONS] <IMAGE> <OUTPUT_DIR>
```

## 特性

1. **逐字节一致**：文件集合（不多不少）与每个文件的内容字节流、符号链接目标，
   与 python-ext4 提取结果完全一致。python 版的所有解析怪癖均已 1:1 复刻（见下文）。
2. **高效率**：零拷贝式批量 pread，工作线程数默认等于 CPU 核数，读写两侧并行流水。
3. **高速度**：小文件按镜像内磁盘偏移排序 + 跨文件读合并（64 KiB 间隙内合并为一次
   顺序读），大文件按 4 MiB 块流式传输。
4. **吃满硬件**：每个工作线程独立发起批量 IO，源盘与目标盘可同时打满；
   读合并窗口把海量随机小读变成顺序大读（HDD 上是数量级的提升，NVMe 上提升队列深度）。
5. **SATA HDD / SATA SSD 双介质优化**：`--disk hdd` 使用"单顺序读线程 + 多写线程"
   流水线消除寻道抖动、加大合并窗口；默认（`--disk ssd`）多读者深队列。
6. **Android fs_config / file_contexts 生成**：`--fsconfig <FILE>`、`--contexts <FILE>`
   生成的文件与 [A.R.T](https://github.com/ELF-RC/A.R.T)（edge 分支）ext4 分解的输出
   **逐字节一致**；不传参数则不生成。
5. **完整 Unicode 文件名**：文件名按原始字节处理（`OsStr`），中文、emoji、
   无效 UTF-8 字节序列的文件名都完整保留。
6. **大文件 + 小文件混合负载**：双通道处理（小文件走合并窗口批量通道，
   ≥2 MiB 的文件走 4 MiB 流式通道），互不阻塞。

## 与 python-ext4 的逐字节一致语义

以下 python 版行为被刻意完整复刻（`src/ext4.rs` 中均有 `PARITY:` 注释标注）：

| 语义 | 说明 |
| --- | --- |
| 目录枚举 | 与 `Directory._opendir` / `opendir` 完全一致的遍历规则 |
| `rec_len == 0` | 按 8 字节步进跳过（怪癖） |
| `inode == 0` / `name_len == 0` | 跳过整条 `rec_len` |
| `rec_len < (8+name_len+3)&~3` | 中止整个目录的解析（与 python `break` 一致） |
| 文件名截断 | 与 ctypes `c_char * 255` 一致：遇 NUL 截断 |
| `DIR_CSUM`(0xDE) 尾项 | 跳过；其他非法 file_type 报错（与 python 一致） |
| 空洞 / 未初始化 extent | 读出全零（`ee_len >= 32768` 为未初始化） |
| 无 EXTENTS 标志的 inode | 全零（python 版不实现块映射） |
| extent 重叠 | 以 BFS 顺序中第一个覆盖该块的 extent 为准 |
| inline data | 从 inode 表 `i_block` 处读取 `i_size` 字节，**不**按 60 字节截断（可越过 inode 边界） |
| 快符号链接 | `i_blocks_lo == 0` 且非 inline，目标在 `i_block` 中；`i_size > 60` 报错 |
| 镜像 EOF 截断 | 短读的块不补零，后续字节流前移（`b"".join` 语义） |
| htree 目录 | 线性扫描（python 的 `opendir` 即如此），根块由 `..` 的大 `rec_len` 自然跳过 |
| 块大小 / 描述符 | `2^(10+s_log_block_size)`；组数由 inode 数推导（python 的怪癖） |
| 校验 | 只查魔数（与 python `verify()` 一致），不做 checksum 校验 |

输出树与 python 版一致的构造规则：跳过 `.` / `..`；目录递归；普通文件写内容；
符号链接按目标字节创建；fifo/设备节点/socket 默认跳过（可用 `--specials mknod` 创建）；
同名重复条目（损坏镜像）以最后一条为准（等价于 python 的 `open(…, 'wb')` 覆盖语义）。

## 用法

```bash
ext4-extract system.img out/                  # 基本用法
ext4-extract --offset 4096 embedded.img out/  # 镜像内嵌于其他文件时指定偏移
ext4-extract --sparse huge.img out/           # 零区域写为稀疏洞（内容字节一致，省空间/提速）
ext4-extract -j 16 system.img out/            # 指定线程数
ext4-extract --preserve system.img out/       # 恢复权限位与时间戳（默认不恢复，与 python 版一致）
ext4-extract --fsconfig fs_config --contexts file_contexts system.img out/
                                              # 同时生成 Android fs_config 与 file_contexts
```

选项：

| 选项 | 说明 |
| --- | --- |
| `-o, --offset <BYTES>` | 文件系统在镜像中的偏移（支持 `0x` 十六进制） |
| `-j, --threads <N>` | 工作线程数（默认 = CPU 数 x4，限制在 4..32） |
| `--sparse` | 零区域写为稀疏洞，而非实写零字节 |
| `--preserve` | 恢复权限位与时间戳（默认不恢复，与 python 版行为一致且最快） |
| `--no-mode` / `--no-times` | 单独关闭权限位 / 时间戳恢复（与 `--preserve` 组合使用） |
| `--specials skip\|mknod` | fifo/字符设备/块设备/socket 的处理方式（默认 skip） |
| `--disk hdd\|ssd` | IO 介质模式（默认 ssd，见下节） |
| `--fsconfig <FILE>` | 生成 Android fs_config（A.R.T 格式），不传则不生成 |
| `--contexts <FILE>` | 生成 Android file_contexts（A.R.T 格式），不传则不生成 |
| `-q, --quiet` | 只输出错误 |

> 注：文件内容与文件集合在任何选项组合下都与 python 版逐字节一致；
> `--sparse` 只影响零字节的物理存储形式（读取结果完全相同）。

## 构建

```bash
cargo build --release
# 产物: target/release/ext4-extract
```

静态链接（便于拷贝到其他机器）：

```bash
rustup target add x86_64-unknown-linux-gnu
RUSTFLAGS='-C target-feature=+crt-static' cargo build --release
```

## 验证逐字节一致性

`tools/` 内含完整的差分测试套件：

```bash
# 1. 生成测试语料（含 htree、块映射、inline data、空洞、非 ASCII 文件名等边界）
python3 tools/gen_corpus.py /tmp/corpus

# 2. 运行差分测试（python-ext4 提取 vs 本工具提取，逐字节比对）
PYTHON_EXT4=/path/to/python-ext4 tools/run_parity.sh /tmp/corpus
```

`tools/py_extract.py` 是基于 python-ext4 的参考提取器（即"python 版"），
`tools/compare_trees.py` 对两棵输出树做严格逐字节比对（文件集合、内容哈希、
链接目标、可选的权限/时间戳）。

## SATA HDD / SATA SSD 介质优化（`--disk`）

不同存储介质的最优 IO 模式完全不同，本工具提供针对性实现。
`--disk` 只接受 `hdd` 或 `ssd`，**不指定时默认 `ssd` 模式**——
多磁盘环境下无法可靠判断输出目录所在设备，故不做自动探测，由用户显式声明。

### SATA 机械硬盘（`--disk hdd`）

HDD 随机 4K 读仅 ~100-180 IOPS，顺序读 ~150-200 MB/s——关键在**消灭寻道**：

1. **单顺序读线程流水线**：所有镜像读取由唯一读线程严格按磁盘偏移顺序发起，
   彻底消除多读者并发导致的磁头寻道抖动；读好的文件流经有界队列交给多个写线程，
   目标盘是 SSD 时写侧仍能打满。
2. **更大的合并窗口**：间隙合并阈值 256 KiB、单窗口 8 MiB（SSD 模式为 64 KiB / 4 MiB），
   顺序流更长、系统调用更少。
3. **大文件由读线程顺序流式处理**（8 MiB 块），读-写局部性最优。
4. `posix_fadvise(POSIX_FADV_SEQUENTIAL)` 提示内核激进预读。

### SATA 固态硬盘（`--disk ssd`，默认）

SSD 随机访问快、需要队列深度：

1. **多读者并发**：每个工作线程独立读+写，设备队列深度 = 线程数。
2. **默认线程超订**：4×CPU（上限 32），充分填充 SSD 内部并行通道。
3. **适度合并**：64 KiB 间隙合并，既减少系统调用又避免多读无用数据。

两种模式输出**逐字节相同**（差分测试对每种模式单独验证）。

## Android fs_config / file_contexts 生成（`--fsconfig` / `--contexts`）

Android 系统镜像重打包需要每个文件的 uid/gid/mode（fs_config）与 SELinux 标签
（file_contexts）。本工具可在解包时同时生成这两个文件，**格式与 A.R.T 项目
（ELF-RC/A.R.T，edge 分支，`Scripts/Extract/ext4.py` 的 `EXT4_EXTRACTOR`）
逐字节一致**——同一镜像下生成的文件与 A.R.T 的输出可直接 `cmp` 通过：

```bash
ext4-extract --fsconfig out/config/system_fs_config              --contexts out/config/system_file_contexts              system.img out/system
```

格式要点（全部复刻 A.R.T 行为，含其怪癖）：

**fs_config**：每行 `<分区名>/<路径> <uid> <gid> <权限八位>`，符号链接行尾附
` <链接目标>`，带 `security.capability` 时附 ` capabilities=0x...`。注意：
- uid/gid 只取 **i_uid/i_gid 低 16 位**（A.R.T 的怪癖，如 uid 70000 输出 4464）；
- 权限为 `i_mode & 07777` 的 4 位八进制（含 suid/sgid/sticky）；
- `capabilities=` 的十六进制拼接算法与 A.R.T 完全相同（含 values[1] > 65535 分支）；
- 文件头部固定 3 行（`/`、`/lost+found`、`<分区名>`），其中 system/vendor 分区
  有各自的特殊顺序与 uid/gid（vendor 用 2000）；
- 条目按目录遍历（DFS）顺序，与 A.R.T 的扫描顺序相同。

**file_contexts**：每行 `/<转义后的分区名/路径> <SELinux 上下文>`，条目按字节序排序；
路径中的 `\^$.|?*+(){}[]` 字符加反斜杠转义；有条目时文件头部固定 4 行
（`/`、`/分区名(/.*)?`、`/分区名`、`/分区名/lost+\found`，上下文取排序后首个匹配
`lost.{2}found` 正则的行，否则 `u:object_r:rootfs:s0`）；镜像中无任何
`security.selinux` xattr 时文件内容为单个换行符。

- 分区名取自**镜像文件名**（A.R.T 的 `__file_name` 算法：basename 在首个 `.img`
  处截断，再截 `.unsparse`）——`system.img` 生成 `system/...` 前缀，与 A.R.T 一致；
- 普通文件/目录/符号链接都会生成条目（硬链接每个路径一行）；
- **不传 `--fsconfig` / `--contexts` 参数时不生成对应文件**；
- 逐字节一致性已通过 6 类测试镜像（含中文文件名、uid>65535、suid、capability
  大小值、特殊字符名字、无 xattr、lost+found 带 context、system/vendor/product
  分区名）与 A.R.T 实际运行输出 `cmp` 验证。

## 性能设计

```
                ┌──────────── 顺序 DFS 遍历（建目录/符号链接，收集文件任务）
                │
  镜像 (pread) ──┼── 小文件通道: 任务按磁盘偏移排序 → 跨文件读合并窗口 → 批量写
                │              (64 KiB 间隙合并 / 单窗口 ≤ 4 MiB)
                └── 大文件通道: 4 MiB 块流式读写，逐段顺序传输
                          ↓
                    输出文件系统
```

- **读合并**：同一批次内磁盘偏移相近的小文件数据合并为一次大读，消除海量随机小读
- **偏移排序**：所有任务按镜像内物理偏移处理，机械盘顺序化、SSD 局部性最优
- **双通道**：大文件不阻塞小文件批次，两类负载并行推进
- **零拷贝**：读窗口直接切片写入输出，无多余缓冲复制
- **元数据最小化**：权限/时间戳各一次系统调用，可关闭

## 基准测试

### 真实 Android GSI 实测（2026-12-30）

官方 Android 18 GSI（developer.android.com 下载，SHA-256 校验通过），
与 python-ext4 提取结果**逐字节比对**：

| 镜像 | 大小 | 条目数 | 逐字节一致 | python-ext4 | ext4-extract | 加速比 |
| --- | ---: | ---: | --- | ---: | ---: | ---: |
| GSI ARM64 (AOSP 无 GMS) | 2.1 GB | 4549 | ✅ 完全一致 | 8.4–8.8 s | **1.4 s** | **6×** |
| GSI ARM64+GMS | 4.08 GB | 4326 | ✅ 完全一致 | 34.4–34.6 s | **2.4–2.7 s** | **14×** |

- 文件集合不多不少（普通文件、目录、符号链接数量均相同）
- 普通文件内容 SHA-256 逐一相同，符号链接目标字节相同
- GMS 版小文件更多、大文件（APK）更大，差距拉大到 14 倍——镜像越接近
  "大量小文件 + 若干大文件"的真实 Android 系统镜像，优势越明显

### 提取逻辑对比（合成镜像，热缓存，输出到内存盘）

| 镜像 | 文件数 | 输出大小 | python-ext4 | ext4-extract | 加速比 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Android 风格小镜像 | 613 | 465 MB | 1.70 s | **0.20 s** | **8.5x** |
| Android 风格中镜像 | 1333 | 572 MB | 1.65 s | **0.24 s** | **7x** |

本工具提取吞吐约 **1.3–2.4 GB/s**。文件越多、镜像越大，差距越大（python 版逐块
构造 BlockIO 对象的开销随块数线性增长，且其 LRU 缓存仅 32 项，大镜像上反复失效）。

### 线程扩展性（同一中镜像，输出到内存盘）

| 线程数 | 1 | 4 | 16 |
| --- | ---: | ---: | ---: |
| 耗时 | 0.48 s | 0.29 s | 0.27 s |

### 本仓库内复现

```bash
# 生成 Android 风格测试镜像（大量小文件 + 若干大文件 + 空洞/符号链接/硬链接）
python3 tools/gen_bench.py /tmp/bench.img 6144

# 对比计时（python 版 vs Rust 版）
tools/bench.sh /tmp/bench.img

# 小规模快速验证（输出放内存盘）
python3 tools/gen_bench.py /tmp/tiny.img 640
./target/release/ext4-extract /tmp/tiny.img /dev/shm/out
```
