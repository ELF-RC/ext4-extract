# ext4-extract-rs 开发测试报告

**高性能 ext4 镜像分解器 —— 与 python-ext4 逐字节一致的 Rust 实现**

| 项目 | 内容 |
|---|---|
| 日期 | 2026-12-29 ~ 2026-12-30 |
| 任务来源 | 基于 [Eeems/python-ext4](https://github.com/Eeems/python-ext4) 分解 Android ext4 系统镜像，纯 Python 实现效率低下 |
| 交付物 | Rust 源码 + 预编译二进制 + 差分测试/基准测试全套工具 + 本报告 |

---

## 1. 任务要求

用户使用 python-ext4 库分解 ext4 Android 系统镜像，痛点是纯 Python 实现低效、其内部文件提取逻辑进一步拉低效率。要求用 Rust 编写 ext4 镜像分解器：

1. 分解效果与 python 版**逐字节一致**；
2. 极高的效率；
3. 极高的分解速度；
4. 尽量吃满硬件所支持的最大性能；
5. 针对"大量小文件 + 一些大文件"的系统镜像场景优化 IO，实现最高提取效率和速度；
6. 特别注意：分解效果与 python 版逐字节一致，不能多文件和少文件；
7. 镜像内文件名为非 ASCII 字符时也要完美支持。

## 2. 交付物清单

```
ext4-extract-rs/
├── REPORT.md                    本报告
├── README.md                    使用文档（含语义对照表、基准数据）
├── Cargo.toml / Cargo.lock      构建配置（仅依赖 libc）
├── ext4-extract-x86_64-linux    预编译二进制（Rust 1.101, release+LTO, 456KB）
├── src/
│   ├── main.rs                  CLI（--offset / -j / --sparse / --preserve / --specials）
│   ├── ext4.rs                  ext4 解析核心（python 怪癖 1:1 复刻，带 PARITY: 注释）
│   └── extract.rs               并行提取引擎（IO 优化核心）
└── tools/
    ├── py_extract.py            python-ext4 参考提取器（逐字节比对的基准真值）
    ├── compare_trees.py         两棵输出树逐字节比对（文件集合/内容哈希/链接目标）
    ├── manifest_tree.py         大镜像清单哈希比对（两棵树不必同时存在）
    ├── gen_corpus.py            测试语料生成器（含畸形注入）
    ├── gen_bad.py               损坏镜像生成器（错误路径一致性测试）
    ├── gen_bench.py             Android 风格基准镜像生成器
    ├── run_parity.sh            一键差分测试（python 版 vs Rust 版）
    └── bench.sh                 一键基准测试
```

## 3. 与 python-ext4 逐字节一致的语义（怪癖复刻清单）

python-ext4 的解析行为存在大量必须精确复刻的细节，否则输出字节流或文件集合会出现差异。
以下行为全部在 `src/ext4.rs` 中以 `PARITY:` 注释标注并 1:1 实现：

| # | python 版行为 | 影响 |
|---|---|---|
| 1 | 目录枚举即线性扫描目录字节流（htree 目录根块由 `..` 的大 rec_len 自然跳过 dx 区域） | 决定文件集合 |
| 2 | `rec_len == 0` 时按 8 字节步进跳过 | 决定文件集合 |
| 3 | `inode == 0` 或 `name_len == 0` 时跳过整条 rec_len | 决定文件集合 |
| 4 | `rec_len < (8+name_len+3)&~3` 时**中止整个目录**的解析 | 决定文件集合（损坏镜像） |
| 5 | 文件名按 ctypes `c_char*255` 语义**遇 NUL 截断** | 决定文件名字节 |
| 6 | `DIR_CSUM`(0xDE) 尾项跳过；其他非法 file_type 报错中止 | 决定文件集合/错误路径 |
| 7 | 空洞、未初始化 extent（ee_len≥32768）读出**全零** | 决定文件内容字节 |
| 8 | 无 EXTENTS 标志的 inode（块映射）读出**全零**（python 不实现块映射） | 决定文件内容字节 |
| 9 | extent 重叠时取 BFS 遍历序中第一个覆盖该块者 | 决定文件内容字节 |
| 10 | inline data：从 inode 表 `i_block` 偏移处读 i_size 字节，**不按 60 字节截断**（可越过 inode 边界） | 决定文件内容字节 |
| 11 | 快符号链接条件 `i_blocks_lo==0 且非 inline`；i_size>60 报错 | 决定链接目标/错误路径 |
| 12 | 镜像 EOF 处的短读块**不补零**，后续字节流前移（`b"".join` 截断视图语义） | 决定文件内容字节 |
| 13 | 组描述符 `bg_inode_table_hi` 位于偏移 40；块组数按 inode 数推导 | 决定 inode 定位 |
| 14 | 结构读取遇镜像 EOF 报 Short read（中止） | 错误路径 |

输出树构造规则：跳过 `.`/`..`；目录递归创建；普通文件写内容字节；符号链接按目标字节创建；
fifo/设备节点/socket 默认跳过（`--specials mknod` 可创建）；损坏镜像中的重名条目以最后一条为准
（等价于 python 脚本 `open(path,'wb')` 的覆盖语义）。文件名全程按原始字节（OsStr）处理，
中文、emoji、日文、韩文、以及非法 UTF-8 字节序列的文件名与链接目标均逐字节保留。

## 4. 性能设计与 IO 优化

针对 Android 系统镜像"大量小文件 + 若干大文件"的负载特征：

```
              ┌─ 阶段1 顺序DFS遍历：仅读镜像、收集任务（不做任何输出IO）
              │    ├─ 目录/符号链接创建 → 阶段2 并行执行
镜像 (pread) ─┤
              └─ 阶段3 文件提取（多线程）
                   ├─ 小文件通道：任务按镜像内磁盘偏移排序
                   │    → 跨文件读合并（64KiB 间隙内合并为一次顺序读，单窗口≤4MiB）
                   │    → 批量写
                   └─ 大文件通道：≥2MiB 文件 4MiB 块流式读写
```

- **读合并**：同批次内磁盘偏移相近的小文件数据合并为一次大读，海量随机小读 → 顺序大读
- **偏移排序**：任务按镜像内物理偏移处理（HDD 顺序化 / SSD 局部性最优）
- **双通道**：大文件不阻塞小文件批次，两类负载并行推进
- **零拷贝**：读窗口直接切片写出；窗口缓冲跨批次复用
- **三阶段全并行**：目录创建、符号链接创建、文件写入均由线程池分担
- **线程策略**：默认 4×CPU（限制 4~32）——IO 密集负载需超订 CPU 才能隐藏元数据延迟；
  实测 j=1→4→16 提取耗时 0.48s→0.29s→0.27s
- **默认不恢复权限位/时间戳**：与 python 版自然行为一致（其脚本亦不恢复），每文件省 2 次
  元数据系统调用；需要时用 `--preserve`
- `--sparse`：零区域写为稀疏洞（读取结果逐字节相同，节省磁盘与写带宽）

### 4.1 Android fs_config / file_contexts 生成（`--fsconfig` / `--contexts`）

Android 系统镜像重打包需要 fs_config（uid/gid/mode）与 file_contexts（SELinux 标签）。
`--fsconfig <FILE>` 与 `--contexts <FILE>` 在解包时同时生成这两个文件，
**格式与 A.R.T（ELF-RC/A.R.T，edge 分支 `Scripts/Extract/ext4.py`）的输出逐字节一致**；
不传参数则不生成。已用 6 类测试镜像（含中文文件名、uid>65535 低16位怪癖、suid 位、
security.capability 大小值两种分支、symlink 带 caps、含正则特殊字符的名字、无 xattr
时 contexts 为单个换行符、lost+found 带 context 时的根上下文探测、system/vendor/product
三种分区名的头部差异）实际运行 A.R.T 并 `cmp` 验证逐字节相同。要点：

- 分区名前缀取自镜像文件名（A.R.T `__file_name` 算法）；
- uid/gid 取 i_uid/i_gid 低 16 位（A.R.T 怪癖）；权限 `i_mode & 07777` 四位八进制；
- fs_config 头部 3 行按分区名（system/vendor/其他）有不同的顺序与 uid/gid；
- file_contexts 路径对 `\^$.|?*+(){}[]` 转义、条目按字节排序、有条目时头部 4 行。

**真实 Android GSI 验证**（官方 Android 18 GSI AOSP ARM64，2.1GB，4549 条目）：
同一镜像下本工具与 A.R.T 实际运行生成的两个文件 **`cmp` 逐字节相同**：

| 文件 | 行数 | MD5（两者相同） |
|---|---:|---|
| system_fs_config | 4552 | c4a816a729b1a66337d3be87275ebb7f |
| system_file_contexts | 4553 | d5482f1bd319d595835a7e1fc4ede2be |

本工具解包+生成两文件共 1.7s，A.R.T 单独分解需 6.5s。

### 4.2 SATA HDD / SATA SSD 双介质优化（`--disk hdd|ssd`，默认 ssd）

| | SATA HDD（机械盘）`--disk hdd` | SATA SSD（固态盘）默认 |
|---|---|---|
| 读并发 | **单顺序读线程**（消灭磁头寻道抖动） | **多读者深队列**（队列深度=线程数） |
| 间隙合并阈值 | 256 KiB | 64 KiB |
| 读窗口上限 | 8 MiB | 4 MiB |
| 大文件块 | 8 MiB 顺序流 | 4 MiB 顺序流 |
| 线程角色 | 1 读 + N 写（有界队列） | N 个读写一体工作线程 |
| 预读提示 | `posix_fadvise(SEQUENTIAL)` | 同左 |

- 默认（不指定 `--disk`）为 **ssd 模式**：多磁盘环境下无法可靠判断输出目录所在
  设备，故不做自动探测，由用户显式声明介质类型。
- HDD 模式的核心流水线：**唯一读线程严格按磁盘偏移顺序读取**，读好的文件流经有界
  队列（背压）交给多个写线程——既消除源盘寻道抖动，又能在目标盘是 SSD 时打满写侧。
- 两种模式输出逐字节一致（差分测试对 `--disk hdd` 单独验证）。

## 5. 测试体系与测试结果

### 5.1 差分测试方法

`tools/run_parity.sh` 对同一镜像分别用 python 参考提取器（`py_extract.py`，基于 python-ext4）
与 Rust 提取器解包，`compare_trees.py` 逐字节比对：目录集合、普通文件集合（SHA-256 + 大小）、
符号链接集合（目标字节）、特殊节点集合。大镜像用 `manifest_tree.py` 生成清单（路径+类型+大小+
内容哈希/链接目标）后 diff。

### 5.2 合成语料差分测试：10/10 通过

| 用例 | 覆盖点 | 结果 |
|---|---|---|
| basic（364 项） | 中文/emoji/日韩/非法UTF-8文件名、255字节长名、含换行/空格名、符号链接(快/慢/链式/相对/绝对/坏目标)、硬链接、块边界尺寸(0/1/4095/4096/4097/65536…)、空洞大文件、权限 | ✅ 逐字节一致 |
| basic_offset | 镜像内嵌于其他文件 +8KiB（`--offset`） | ✅ 一致 |
| old | 无 extent 块映射镜像 + 无 filetype 目录（python 读全零的怪癖） | ✅ 一致 |
| htree（3001 项） | 1K 块强制哈希树目录 | ✅ 一致 |
| inline | inline data 文件 | ✅ 一致 |
| patched（364 项） | 畸形注入：未初始化 extent、文件中段空洞、EOF 短读移位、i_size>60 inline 越界读、块映射伪装、i_size>实际块数尾部补零 | ✅ 逐字节一致 |
| patched_sparse | `--sparse` 输出模式 | ✅ 读取结果一致 |
| bad_magic / bad_ft / bad_symlink | 损坏镜像（坏魔数/非法 file_type/超长快链接） | ✅ 两边同样报错 |

另在 1333 文件 Android 风格基准镜像上验证 1420 项逐字节一致。

### 5.3 真实 Android GSI 测试（2026-12-30）

**测试镜像**：Google 官方 Android 18 GSI（developer.android.com 发布，googledownloads.cn 镜像下载，
SHA-256 与官网公布值一致），解压后为原始 ext4 `system.img`：

| | GSI ARM64（AOSP 无 GMS） | GSI ARM64 + GMS |
|---|---|---|
| 文件名 | aosp_arm64-exp-DP21.261204.009-…-b2084319.zip | gsi_gms_arm64-exp-DP21.261204.009-…-d83220d6.zip |
| system.img 大小 | 2,116,079,616 B（2.1 GB） | 4,079,435,776 B（4.08 GB） |
| 文件系统 | raw ext4，块 4096 / inode 256 | raw ext4，块 4096 / inode 256 |
| 特性 | extent,dir_index,filetype,sparse_super,large_file,huge_file,uninit_bg,dir_nlink,extra_isize,shared_blocks | 同左 |
| 条目构成 | 3764 文件 + 339 符号链接 + 446 目录 = 4549 | 4326 项，解出内容 3.8 GB |

**结果一：解包文件是否相同 —— 两轮均逐字节一致、不多不少**

- 无 GMS 版：全树比对 `TREES IDENTICAL (4549 entries compared)`；
  3764 个普通文件内容 SHA-256 逐一相同、339 个符号链接目标字节相同、446 个目录相同。
- GMS 版：逐字节清单 diff `MANIFESTS IDENTICAL`（4326 项）。

**结果二：解包速度对比**（热缓存、同一文件系统、各 2 轮取范围）

| 镜像 | python-ext4 | ext4-extract (Rust) | 加速比 | Rust 吞吐 |
|---|---:|---:|---:|---:|
| 无 GMS（2.1GB / 4549 项） | 8.4 – 8.8 s | **1.38 – 1.45 s** | **≈ 6×** | ≈1.3 GB/s |
| 带 GMS（4.08GB / 4326 项 / 3.8GB） | 34.4 – 34.6 s | **2.39 – 2.67 s** | **≈ 14×** | ≈1.5 GB/s |

规律：两镜像条目数相近，但 GMS 版小文件更密集、APK 更大更碎，python 版耗时暴涨 4 倍
（8.4s→34.5s），Rust 版不到 1 倍（1.4s→2.5s）——镜像越接近"大量小文件 + 若干大文件"的
真实 Android 系统镜像，优势越大。

### 5.4 合成镜像提取逻辑对比（热缓存，内存盘输出，隔离纯提取开销）

| 镜像 | 文件数 | 输出 | python-ext4 | ext4-extract | 加速比 |
|---|---:|---:|---:|---:|---:|
| Android 风格小镜像 | 613 | 465 MB | 1.70 s | **0.20 s** | 8.5× |
| Android 风格中镜像 | 1333 | 572 MB | 1.65 s | **0.24 s** | 7× |

线程扩展性（中镜像）：j=1 0.48s → j=4 0.29s → j=16 0.27s。

## 6. 使用方法

```bash
# 构建
cargo build --release          # 产物 target/release/ext4-extract

# 基本用法
ext4-extract system.img out/                  # 解包
ext4-extract --offset 4096 embedded.img out/  # 镜像内嵌时指定偏移（支持 0x 十六进制）
ext4-extract --sparse huge.img out/           # 零区域写为稀疏洞（内容字节一致）
ext4-extract -j 16 system.img out/            # 指定线程数
ext4-extract --preserve system.img out/       # 恢复权限位与时间戳（默认不恢复）

# 逐字节一致性验证
PYTHON_EXT4=/path/to/python-ext4 tools/run_parity.sh /path/to/corpus
```

选项：`-o/--offset`、`-j/--threads`、`--sparse`、`--preserve`、`--no-mode`、`--no-times`、
`--specials skip|mknod`、`--disk hdd|ssd`（默认 ssd）、`--fsconfig <FILE>`、`--contexts <FILE>`、`-q/--quiet`。

## 7. 已知限制与说明

1. 输入为**原始 ext4 镜像**；Android sparse 格式镜像需先转换（`simg2img`）。
2. 默认不恢复权限位/时间戳（与 python 版自然行为一致）；`--preserve` 开启。
3. 设备节点/fifo/socket 默认跳过（python 自然提取亦不创建）；`--specials mknod` 可创建。
4. 损坏镜像中同目录重名条目的处理顺序与 python 略有差异（合法镜像完全一致）。
5. xattr（如 SELinux context）不提取——如需可作为后续扩展。
6. 已在官方 Android 18 GSI 上验证；其他版本 GSI / 厂商镜像可运行 `run_parity.sh` 复验。

## 8. 测试环境

| 项 | 值 |
|---|---|
| CPU | Intel Xeon Platinum 8575C × 3 vCPU |
| 内存 | 5.9 GB |
| 系统 | Linux 6.12 (x86_64) |
| 工具链 | Rust 1.101.0 / Python 3.12.3 / e2fsprogs 1.47.0 |
| 参考库 | Eeems/python-ext4（main 分支） |
| GSI 来源 | developer.android.com（Android 18 DP21.261204.009，SHA-256 校验通过） |

## 附录A：GSI 镜像校验和（SHA-256）

```
b20843195a8d28aa117bca314c9df2b660ff1b0b1aeab29e040a3eb9112bcef3  aosp_arm64-exp-DP21.261204.009-17239458-b2084319.zip
d83220d60bed1d50fe55edabc26a128b8d7811faced8b8aa35f9db20f2ba4c22  gsi_gms_arm64-exp-DP21.261204.009-17239458-d83220d6.zip
```

## 附录B：真实 GSI 上的比对方式

无 GMS 版两棵树同时存在，`tools/compare_trees.py` 直接逐字节比对；
GMS 版单树即 3.8GB，采用 `tools/manifest_tree.py` 分别生成清单后 diff，两者等价。
