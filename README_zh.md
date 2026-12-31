# ext4-extract

[English](README.md) | [中文](README_zh.md)

用 Rust 编写的高性能 ext4 镜像解包工具。

`ext4-extract` 将原始 ext4 文件系统镜像——Android 系统分区、固件转储、嵌入式
Linux 根文件系统——解包为目录树。它为速度与精确性而打造：完整的 Android 系统
镜像以超过 1 GB/s 的速度解包，每个文件都逐字节还原。解包的同时还可以生成
Android 重打包所需的 `fs_config` 与 `file_contexts` 元数据文件。

```
ext4-extract system.img out/
```

## 特性

- **快速** —— 并行提取，按磁盘偏移排序的合并读；真实与合成 Android 镜像上实测
  1.3–2.4 GB/s
- **逐字节精确** —— 文件内容与符号链接目标完全一致；零区域与各种特殊磁盘布局
  均正确处理
- **内嵌文件系统** —— `--offset` 可提取位于大镜像内任意偏移处的文件系统
  （十进制或十六进制）
- **完整的文件名支持** —— 文件名按原始字节处理：中文、emoji 等非 ASCII 名字，
  甚至非法 UTF-8 字节序列，都原样保留
- **稀疏输出** —— `--sparse` 将零区域存为洞（文件内容完全一致，节省磁盘与写带宽）
- **SATA HDD / SATA SSD 双介质优化** —— `--disk hdd|ssd` 可选顺序读流水线
  （机械盘无寻道抖动）或深队列并发（固态盘）；默认 `ssd`
- **Android 元数据生成** —— `--fsconfig` 与 `--contexts` 写出重打包 Android 分区
  所需的每文件 uid/gid/mode 与 SELinux 标签；不传参数则不生成
- **元数据恢复** —— `--preserve` 恢复镜像中的权限位与纳秒级时间戳
- **体积小巧** —— 单个静态二进制（约 500 KB），唯一依赖 `libc`

## 构建

```bash
cargo build --release
# 产物: target/release/ext4-extract
```

## 使用方法

```
ext4-extract [OPTIONS] <IMAGE> <OUTPUT_DIR>
```

`<IMAGE>` 为原始 ext4 镜像文件，`<OUTPUT_DIR>` 不存在时会自动创建。

| 选项 | 说明 |
| --- | --- |
| `-o, --offset <BYTES>` | 文件系统在镜像中的偏移（十进制或 `0x…`） |
| `-j, --threads <N>` | 工作线程数（默认 = CPU 数 ×4，限制在 4–32） |
| `--sparse` | 零区域存为洞，而非实写零字节 |
| `--preserve` | 恢复权限位与时间戳（默认关闭） |
| `--no-mode` | 不恢复权限位 |
| `--no-times` | 不恢复访问/修改时间 |
| `--specials skip\|mknod` | fifo/socket/设备节点的处理方式（默认 skip） |
| `--disk hdd\|ssd` | IO 介质模式（默认 `ssd`） |
| `--fsconfig <FILE>` | 生成 Android `fs_config` 文件到 `<FILE>` |
| `--contexts <FILE>` | 生成 Android `file_contexts` 文件到 `<FILE>` |
| `-q, --quiet` | 只输出错误 |
| `-h, --help` | 显示帮助 |
| `-V, --version` | 显示版本 |

### 示例

```bash
# 解包系统镜像
ext4-extract system.img out/

# 提取内嵌于完整转储中偏移 4 KiB 处的分区
ext4-extract --offset 4096 dump.img out/

# 解包并生成重打包用的 Android 元数据
ext4-extract --fsconfig out/system_fs_config \
             --contexts out/system_file_contexts \
             system.img out/system

# 旋转介质输入（SATA 机械硬盘）
ext4-extract --disk hdd system.img out/

# 稀疏输出：字节相同，零区域变为洞
ext4-extract --sparse system.img out/

# 恢复镜像中的权限位与时间戳
ext4-extract --preserve system.img out/
```

## 解包行为

解包结果精确还原文件系统内容：

- **目录**递归创建；条目按磁盘顺序处理。重名条目（损坏镜像）以最后一条为准。
- **普通文件**包含精确的文件字节。空洞与未初始化 extent 读出为零，inline data
  文件从 inode 表读取，镜像末尾截断的块不补零而是让后续字节流前移。使用传统
  块映射而非 extent 的 inode 读出为零。
- **符号链接**按精确的目标字节创建（快链接与慢链接均支持）。
- **硬链接**按路径逐个解为独立文件。
- **fifo、socket 与设备节点**默认跳过（给出警告）；`--specials mknod` 则创建。
- **未知 inode 类型**跳过并给出警告。
- **元数据**：默认按进程 umask 与当前时间创建文件。`--preserve` 恢复镜像中存储
  的权限位（`mode & 07777`，含 suid/sgid/sticky）与访问/修改时间戳（纳秒精度）。
  uid/gid 归属不变（需要 root），扩展属性不写入解出的文件树。

## Android fs_config 与 file_contexts

重打包 Android 分区时，每个文件需要其 uid/gid/mode（`fs_config`）与 SELinux
标签（`file_contexts`）。`--fsconfig <FILE>` 与 `--contexts <FILE>` 在解包时
同时生成这两个文件；不传参数则不生成。

两个文件中的路径前缀取自镜像文件名（`system.img` → `system/...`）。普通文件、
目录与符号链接每个路径生成一条记录（硬链接每个路径一行）。

**fs_config** —— 每条记录一行，按目录遍历顺序：

```
/ 0 0 0755
/lost+found 0 0 0700
system 0 0 0755
system/bin/sh 0 2000 0755 capabilities=0xc00000
system/bin/link 0 2000 0644 /system/bin/toybox
system/cache 1000 2001 0770
```

- 字段：`<路径> <uid> <gid> <权限>`，权限为四位八进制（`i_mode & 07777`，
  含 suid/sgid/sticky 位）。
- uid/gid 取磁盘上 inode 值的低 16 位。
- 带 `security.capability` 属性的文件在行尾附 ` capabilities=0x…`
  （标准 Android capability 编码）。
- 符号链接行以链接目标结尾。
- 开头三行为固定头部，其顺序与 uid/gid 取决于分区名：`system` → `/`、
  `/lost+found`、`system`；`vendor` → `/ 0 2000 0755`、`vendor 0 0 0755`、
  `vendor 0 2000 0755`；其他名称 → `/`、`<名称>`、`/lost+found`。

**file_contexts** —— 每条记录一行，按字节序排序：

```
/ u:object_r:rootfs:s0
/system(/.*)? u:object_r:rootfs:s0
/system u:object_r:rootfs:s0
/system/lost+\found u:object_r:rootfs:s0
/system/bin/sh u:object_r:shell_exec:s0
/system/etc/test\.conf u:object_r:system_file:s0
```

- 字段：`/<路径> <SELinux 上下文>`，取自每个条目的 `security.selinux` 扩展
  属性；没有该属性的条目不生成行。
- 路径中的 `\ ^ $ . | ? * + ( ) { } [ ]` 字符用反斜杠转义（因此 `lost+found`
  写作 `lost+\found`，`test.conf` 写作 `test\.conf`）。
- 至少存在一条记录时，开头追加四行固定头部；根上下文取排序后首个匹配
  `lost..found` 的行，否则为 `u:object_r:rootfs:s0`。没有任何条目带标签时，
  文件内容为单个换行符。

生成的文件是稳定的：同一镜像总是产生相同的字节。

## IO 介质模式：SATA HDD 与 SATA SSD

| | `--disk hdd`（旋转介质） | `--disk ssd`（默认） |
| --- | --- | --- |
| 读并发 | 单顺序读线程 | 每个工作线程一个读者 |
| 读合并间隙 | 256 KiB | 64 KiB |
| 读窗口大小 | 8 MiB | 4 MiB |
| 大文件流式块 | 8 MiB | 4 MiB |
| 线程角色 | 1 读 + N 写（有界队列） | N 个读写一体工作线程 |

在旋转介质上，多个读者并发读取不同镜像区域会导致磁头频繁寻道，吞吐崩到随机
IOPS 级别；因此 `hdd` 模式用唯一读线程严格从头到尾顺序读镜像，装配好的文件流
交给并行写线程。固态存储没有此惩罚且受益于队列深度，故默认模式并发读写。

## 性能

在 Intel Xeon Platinum 8575C（3 vCPU）、tmpfs 输出上实测：

| 负载 | 大小 | 耗时 | 吞吐 |
| --- | ---: | ---: | ---: |
| Android 18 GSI `system.img`（4549 条目） | 2.1 GB | 1.4 s | ~1.3 GB/s |
| Android 18 GSI 带 GMS（4326 条目） | 4.0 GB / 内容 3.8 GB | 2.4 s | ~1.5 GB/s |
| 合成树（1333 个文件） | 572 MB | 0.24 s | ~2.4 GB/s |

线程扩展性（合成镜像）：1 线程 0.48 s → 4 线程 0.29 s → 16 线程 0.27 s。
提取按设计是 IO 密集型的：默认线程数超订 CPU 以隐藏每文件创建延迟。

## 随附工具

`tools/` 目录包含开发过程中使用的验证与基准工具：

- `gen_corpus.py` —— 构造覆盖各种边界情况的 ext4 测试镜像（哈希树目录、块映射
  inode、inline data、空洞、未初始化 extent、短读、非 ASCII 与非法 UTF-8
  文件名、符号链接、硬链接、1K/4K 块、32/64 位描述符），并向镜像注入畸形结构
- `gen_bad.py` —— 生成损坏镜像用于错误路径检查
- `compare_trees.py` / `manifest_tree.py` —— 精确的树比对（文件集合、内容哈希、
  链接目标），可并排比对，也可对放不下两棵树的超大镜像用清单比对
- `run_parity.sh` —— 差分测试运行器（同时覆盖 `--disk hdd`）
- `gen_bench.py` / `bench.sh` —— Android 风格基准镜像生成器与计时脚本

## 限制

- 输入必须是原始 ext4 镜像。Android sparse 格式镜像需先转换（如 `simg2img`）。
- 不恢复 uid/gid 归属（需要 root）；扩展属性仅用于生成元数据文件，不写入解出的
  文件树。
- 特殊文件默认跳过，除非指定 `--specials mknod`。
- 外部 xattr 块损坏时跳过并给出警告（提取本身仍会成功）。

## 许可证

MIT

仓库：<https://github.com/ELF-RC/ext4-extract>
