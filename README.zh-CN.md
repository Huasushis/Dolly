# Dolly

[English](README.md)

Dolly 运行一组相互独立的程序（称为模块），并在它们之间传递消息。每个模块可以用你喜欢的语言编写，以自己的进程运行，并拥有自己的持久状态。

它提供：

- **不丢失，也不重复计数。** 接收消息、修改状态、发出新消息，这三件事一起保存。进程崩溃或断电之后，每个模块都从原来的位置继续。
- **一个模块拖不垮其他模块。** 慢的模块只会让向它发送的模块变慢。出错的模块会被重启，仍不行就会被停用。
- **模块之间互不知晓。** 谁与谁相连由模板决定。同一个模块可以用不同的参数使用多次。
- **没有服务器，也不依赖云。** 一个程序，每个应用一个目录。不开放任何网络端口，除非你启用[网页控制台](docs/instances.md#in-a-browser)，在其中绘制、观察和修改你的应用。

Dolly 在单台 Linux 机器上运行。项目还很年轻：文件格式和协议是第 1 版，但尚未正式发布。

## 试一试

需要 Linux。构建 Dolly 需要 [Rust](https://rustup.rs)，运行示例需要 Python 3.11 和 Node.js 20，另外需要 [bubblewrap](docs/confinement.md#requirements)，它把模块与你的文件隔离开。

```sh
git clone https://github.com/Huasushis/Dolly && cd Dolly
cargo install --path crates/dolly-cli --locked
dolly package install examples/packages/meter examples/packages/tally
dolly init demo examples/templates/two-meters.json
dolly run demo --until-idle
```

这个模板把两个用 Python 写的 `meter` 模块连接到两个用 JavaScript 写的 `tally` 模块。每个 meter 发送一个数，每个 tally 把收到的数乘以自己的系数后累加：

```text
L（每次加 2）──┐         ┌──> U（系数 2）
               ├── H ────┤
R（每次加 3）──┘         └──> V（系数 5）
```

`dolly inspect demo` 显示结果：`U` 是 10，`V` 是 25。再运行一次，两个 meter 从 4 和 6 继续，总和变成 30 和 75。

## 在网页里连接模块

[启用网页控制台](docs/instances.md#in-a-browser)后，运行 `dolly web open`，用本机浏览器打开它给出的一次性地址。在“新建实例”或已有实例的“连接”页中操作。

1. 添加两个模块，把右侧的蓝色实心输出点拖到另一个模块左侧的绿色空心输入点。也可以依次点击两端，或用键盘分别按回车键。
2. 两端之间会出现一个[集线器](docs/files.md#hubs)。把其他端口拖到它上面，就能让多个模块共享这条消息流。每个输入都会收到所有输出发送的消息。
3. 按 `Esc` 取消连线，双击已有连线可移除，用“撤销”恢复上一次编辑。点“适应画布”查看全图。
4. 新实例点“创建”。已有实例先点“查看变更”，核对影响后再点“应用变更”。拖动模块只改变布局。

## 让两个模块持续交流

在“连接”页中把第二个模块的输出连回第一个模块，选“持续限速”。[双向示例](examples/templates/two-way.json)让 A 和 B 共享额度，最多积攒 2 条，每 500 毫秒补充 1 条。一次往返通常消耗 2 条。已有固定预算的模板仍在预算用完时停止发布。

```sh
dolly package install examples/packages/relay
dolly init exchange examples/templates/two-way.json
dolly run exchange
```

按 Ctrl+C 停止，再运行同一实例可继续。主动发送接近队列上限时，系统会为“消费并回复”预留空间。请先[更新模块内的开发库](docs/module-guide.zh-CN.md#持续双向交流)。限速无法判断交流是否仍有价值。需要总量上限时，选固定预算。

## 编写自己的模块

```sh
dolly module new doubler
dolly module test doubler
```

下面就是一个完整的模块：

<!-- file: crates/dolly-cli/templates/python/main.py -->
```python
import dolly_module

# Every port from dolly-package.json, with the formats read or sent there.
module = dolly_module.Module(inputs={"x": ["json"]}, outputs={"y": ["json"]})


@module.on_message("x", sends="y")
def multiply(step):
    # Saved together when this function returns: the state, the removal of the
    # message, and the message sent.
    step.state = (step.state or 0) + 1
    result = step.message.data["value"] * module.values["factor"]
    step.send("y", {"value": result, "number": step.state})


module.run()
```

进程无论在这个函数的哪一处被终止，消息都会重新送达，并且只计数一次。接下来请看 **[模块作者指南](docs/module-guide.zh-CN.md)**。

## 文档

| 读者 | |
|---|---|
| 模块作者 | [编写模块](docs/module-guide.zh-CN.md) · [测试模块](docs/testing-modules.md) · [协议](docs/protocol.md)（用于其他语言） |
| 使用者 | [包、模板与部署文件](docs/files.md) · [运行实例](docs/instances.md) · [网络服务](docs/services.md) · [模块能做什么](docs/confinement.md) · [命令](docs/cli.md) · 供程序使用的[管理接口](docs/management.md) |
| 贡献者 | [Dolly 如何工作](docs/architecture.md) · [检查与测量结果](docs/evidence.md) · [参与贡献](CONTRIBUTING.md) |

除模块作者指南外，其他文档目前只有英文版。

## Dolly 不是什么

- 不是虚拟机。模块[被隔离](docs/confinement.md)，只能使用你给它的东西，但和你的其他程序共用同一个内核。
- 不是分布式系统。一个实例的所有模块都在同一台机器上运行。
- 不适合极高的消息速率。每条消息会多次写入存储。[历史基准测试](docs/evidence.md#speed)在一台机器上测得满载吞吐量中位数为每秒 216 到 1,270 条，具体取决于消息大小和模块对数。

## 许可证

[MIT](LICENSE)
