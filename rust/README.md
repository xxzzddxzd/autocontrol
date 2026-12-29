# autocontrol（Rust 版）

仓库根目录 Python 包 `autocontrol/` 的 Rust 移植。命令和选项与 Python 版相同，登记表、私有目录、数据库和协议也沿用同样的格式，概念和运维规则见根目录的 [README.md](../README.md)。

## 构建与运行

需要 Rust ≥ 1.86。在仓库根目录：

```
cargo build --release --manifest-path rust/Cargo.toml
rust/target/release/autocontrol <命令> (--manifest <清单> | --project <名称>) ...
```

根目录文档里的 `python3 -B run.py <命令>` 都换成这个程序。和 Python 版一样，`--manifest` 和 `--project` 都不写时，默认用内置适配器跑真实执行器。

## 开发

```
cd rust
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

测试不访问飞书，也不运行真实执行器；需要 `python3` 来跑假执行器。本机有 yslzm 目录时，会只读加载它的上报定义做一致性检查，没有就跳过。

## 从 Python 版切换

切换还没有在真实环境里做过。两版使用同一把 `console.lock`，同一时间只应运行一个总控。

1. 等各项目都不在执行中，再按根目录 README 的「停止总控」停掉 Python 总控。
2. 用 Rust 程序运行 `projects`，核对登记的项目。
3. 先对一个项目运行 `once --observe-only`，核对卡片或看板。
4. 运行 `console`；需要开机自启时运行 `autostart`，它使用同一个代理名 `local.autocontrol.console`，会改为启动 Rust 程序。
5. yslzm 的旧入口 `run_scheduled.py` 仍指向 Python 版，直到用 Rust 程序重新 `register` 一次。

## 与 Python 版的主要区别

- **执行器的 Python**：没有指定 `--python` 时使用 PATH 里的 `python3`，Python 版用的是自己的解释器。
- **换新代码**：总控看的是程序文件本身，重新构建并替换这个文件，就会触发两轮之间的换新。
- **旧入口**：`run_scheduled.py` 启动 Rust 程序，并用调用它的解释器运行执行器。
- **登录跳转**：看板的 `next` 地址含有可见 ASCII 以外的字符时改为 `/`。
- **输入检查更严**：执行器输出里的 `NaN`、`Infinity` 和不成对的代理字符算无效 JSON；格式错误的清单一律报告问题，不会抛出异常。
- **输出顺序**：`once` 等命令输出的 JSON 按键名排序；准入检查里同一项的多个问题，列出顺序可能不同。
- **错误输出**：失败信息一律写到标准错误。
