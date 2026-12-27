# 编写模块

[English](module-guide.md)

模块是一个程序：它接收消息，记住一些东西，并发出消息。Dolly 负责启动它、把消息送给它、保存它的状态，并在崩溃后重新启动它。本指南介绍如何用 Python、JavaScript 或 Rust 编写模块。其他语言也可以，直接实现[协议](protocol.md)即可。

- [第一个模块](#第一个模块)
- [模块看到什么](#模块看到什么)
- [步骤：哪些内容一起保存](#步骤哪些内容一起保存)
- [接收](#接收)
- [发送](#发送)
- [状态](#状态)
- [时间](#时间)
- [耗时的工作](#耗时的工作)
- [附件](#附件)
- [动作](#动作)
- [Dolly 之外的影响](#dolly-之外的影响)
- [参数](#参数)
- [网络服务](#网络服务)
- [文件夹、密钥与监听地址](#文件夹密钥与监听地址)
- [文件与日志](#文件与日志)
- [出错时会发生什么](#出错时会发生什么)
- [发布与更新包](#发布与更新包)
- [各语言的写法](#各语言的写法)
- [限制](#限制)
- [检查清单](#检查清单)

## 第一个模块

```sh
dolly module new doubler                      # 或者加 --language node
dolly module test doubler
```

Rust 项目使用以下命令。生成的项目在 `sdk/` 中带有本机 Dolly 对应的开发库。首次构建时 Cargo 可能下载第三方依赖。保留首次构建生成的 `Cargo.lock`，以便下次使用相同的版本。

```sh
dolly module new doubler --language rust
sh doubler/build.sh
dolly module test doubler/package
```

Python 包中有以下文件。

| 文件 | 用途 |
|---|---|
| `dolly-package.json` | 声明端口和参数，即[包清单](files.md#package-manifest) |
| `main.py` | 你的程序 |
| `dolly_module.py` | 开发库（SDK）：单个文件，没有依赖。它属于你的包，因此以后的 Dolly 版本不会破坏它 |
| `tests/*.json` | [测试用例](testing-modules.md)，由 `dolly module test` 运行 |

程序很短：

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

用 JavaScript 写同样的模块：

<!-- file: crates/dolly-cli/templates/node/main.mjs -->
```js
import { Module } from "./dolly-module.mjs";

// Every port from dolly-package.json, with the formats read or sent there.
const module = new Module({ inputs: { x: ["json"] }, outputs: { y: ["json"] } });

module.onMessage("x", { sends: "y" }, (step) => {
  // Saved together when this function returns: the state, the removal of the
  // message, and the message sent.
  step.state = (step.state ?? 0) + 1;
  const result = step.message.data.value * module.values.factor;
  step.send("y", { value: result, number: step.state });
});

await module.run();
```

用 Rust：

<!-- file: crates/dolly-cli/templates/rust/main.rs.txt -->
```rust
use dolly_module::{Module, Result, json};

fn main() -> Result<()> {
    // Every port from dolly-package.json, with the formats read or sent there.
    let mut module = Module::new(&[("x", &["json"])], &[("y", &["json"])])?;
    let factor = module.config().values["factor"].as_i64().unwrap_or(1);

    module.on_message("x", Some("y"), move |step| {
        // Saved together when this returns `Ok`: the state, the removal of
        // the message, and the message sent.
        let count = step.state.as_u64().unwrap_or(0) + 1;
        step.state = count.into();
        let value = step.message().data["value"].as_i64().ok_or("\"value\" is not an integer")?;
        step.send("y", json!({"value": value * factor, "number": count}))
    });

    module.run()
}
```

要使用这个模块，先安装包，再在[模板](files.md#instance-template)里把它与其他模块连接起来。[README](../README.zh-CN.md) 里有例子。

## 模块看到什么

模块有若干带名字的**端口**：消息从输入端口到达，从输出端口发出。模块不知道还有哪些模块存在，连接关系由搭建实例的人决定。因此同一个包可以用在许多地方，也可以用不同的参数同时运行两份。

你的程序收到消息时，消息并没有被移除。只有当程序表示处理完毕，它才会被移除。

每条消息都是一个字典：

```json
{
  "data": {"title": "Report", "pages": 12, "cover": "iVBORw0KGgo="},
  "type": {"cover": "image/png"},
  "alt": {"cover": "A blue book"}
}
```

`data` 存放值。除非 `type` 另有说明，字符串的格式是 `text`，其他值的格式是 `json`。每个输入端口列出自己能读的格式。其他格式的条目不会送达，但会列在 `step.message.missing` 里，并附上 `alt` 中的说明文字。所以发送方可以加入新格式的条目，而不影响已有的接收方。

## 步骤：哪些内容一起保存

你编写的是**处理函数**：有事可做时，由开发库调用它。每调用一次就是一个**步骤**（step），相当于对本模块数据的一次事务。在一个步骤里，处理函数可以：

- 修改 `step.state`；
- 消费触发这次调用的消息，这是默认行为；
- 用 `step.send` 发送一条消息。

处理函数返回时，这些内容一起保存。如果在那之前处理函数抛出错误，或者机器断电，就什么都不保存，同一条消息会再次送达。因此绝不会出现一条消息被状态计了两次，也不会出现消息已经发出、而触发它的消息却没有被消费的情况。

处理函数不会同时运行，所以不需要加锁。

一个步骤只能发送一条消息。要发送多条，把其余的放进状态，再由 `on_writable` 处理函数逐条发送，见[发送](#发送)。

## 接收

```python
@module.on_message("x", sends="y")
def handle(step):
    step.message.data      # 这个输入端口能读的条目
    step.message.type      # 每个条目的格式
    step.message.alt       # 说明文字
    step.message.missing   # 其他格式的条目的名字
    step.message.ref       # 这条消息的标识，见“Dolly 之外的影响”
```

在 `sends` 里写明你要发送到哪个输出端口。这样，只有该端口有空位时才会调用处理函数。如果不写，输出端口满了会让整个模块停下来等；写了之后，其他端口的处理函数可以继续工作。

如果暂时还不能处理这条消息，调用 `step.keep()`。消息会留在该输入端口的最前面，等别的情况发生变化后，处理函数会再次被调用。同一端口后面的消息会排在它后面等待，过一段时间发送方也不得不等待。这是有意的设计：慢的模块由此让上游慢下来，而不是积攒无穷无尽的队列。

同一个连接点（hub）的消息按发布的顺序到达，所有接收方看到的顺序相同。如果一个输入端口接在多个连接点上，它们轮流提供消息，彼此之间没有先后顺序的保证。

输入端口里的消息总得有人消费。如果不需要某条消息，直接返回即可，这样就消费掉了。

## 发送

`step.send(port, data, type=…, alt=…)` 在步骤保存时发送。

如果不是因为收到消息而发送，就用 `on_writable`。只要输出端口有空位，处理函数就会被调用：

<!-- file: examples/packages/meter/main.py -->
```python
@module.on_writable("v")
def measure(step):
    state = step.state or {"total": 0, "run": None, "sent": 0}
    if state["run"] != RUN:
        state["run"], state["sent"] = RUN, 0
    if 0 < module.values["count"] <= state["sent"]:
        return
    state["total"] += module.values["step"]
    state["sent"] += 1
    step.state = state
    step.send("v", {"v": state["total"]})
```

如果它返回时没有发送任何消息，那么只有在情况变化后才会再次被调用，例如有消息到达，或者另一个处理函数完成了一个步骤。它不会空转。

输出端口可以不连接任何东西。这时 `send` 什么也不做，所以可选的输出不需要特殊处理。如果生成消息的代价很高，可以先用 `module.connected("y")` 查看是否有人接收。

步骤保存之后，送达是确定的，但需要时间：消息要经过输出端口的队列、连接点，以及每个接收方的队列。

## 持续双向交流

启用持续限速之前，请更新参与模块随包携带的开发库，并用新版本号发布。登记消息处理函数时声明回复目标，例如 `@module.on_message("receive", sends="send")`。主动发送接近容量上限时，系统会为同一步里的消费和回复预留空间。旧版客户端只看普通可写列表，可能错过这次机会。

[双向示例](../examples/packages/relay/main.py)只发起一次交流，重启后从上次保存的状态继续。需要先消费、以后再发送时，给待处理状态设上限，并明确饱和时的行为。输出可写通知不负责定时。回路之外的独立状态报告请使用独立输出，避免慢读者阻塞同一次发布。

## 反复读取输入的当前值

两支温度计的输出可以接到显示器的同一个输入。各自保留最新读数。即使两支都报 21 度也能区分来源。使用原有端口和接线即可。

```python
# 温度计的处理函数里
step.set_current("reading", 21)

# 显示器里
@display.on_change("readings")
def redraw(step):
    step.state = [r["value"] for r in step.current("readings")]
```

任何处理函数都能读取。一个步骤内对同一个输入的多次读取返回同一份快照。启动时已有可读的值，或者之后发生了变化，才会调用变化处理函数。最后一个值被撤回也算变化。要在启动时处理空输入，可在 `on_start` 中主动读一次。连续变化可以合并，必须逐条处理的内容仍应发送消息。

把值设为 `None` 可以撤回。重复写同一值不会再通知。后来接入也能读到已发布的值。进程重启后值还在。需要判断是否过时时，请在值里带上时间。仅改变值不会启动休眠的按需模块。

接收消息时，Python 和 JavaScript 用 `step.source`，Rust 用 `step.source()` 查看直接发送者及其输出的两个标识。同一个接收者可以将它们和当前值中的 `source` 比较。标识不包含图里的名字。旧宿主不提供这项功能。

JavaScript 对应的调用是 `step.setCurrent`、`await step.current` 和 `module.onChange`，Rust 是 `step.set_current`、`step.current` 和 `module.on_change`。限制和通知规则见[当前值协议](protocol.md#current)。

## 状态

`step.state` 可以是任何 JSON 值，最大 256 KiB，首次启动时是 `None`。可以就地修改，也可以赋新值。它在重启、崩溃和更新包之后仍然保留。

- 把继续工作所需的内容都放进去。程序里的变量在进程结束时就没有了，而进程随时可能结束。
- 整数必须在 ±(2⁵³ − 1) 之内，更大的数请用字符串。
- 数据更多时，使用[附件](#附件)，或者写进工作目录里的文件，在状态里只记文件名。先写好文件，再在状态中引用它。文件不属于事务。
- 状态里值得别人关注的数字可以声明为[指标](files.md#metrics)（英文），程序本身不需要做任何事。
- 如果新版本的程序需要不同的结构，见[发布与更新包](#发布与更新包)。

## 时间

```python
@module.every(60)              # 单位是秒
def report(step): ...

module.call_later(5, handler)  # 只调用一次
```

定时器只存在于进程中。重启之后，`every` 重新开始计时，`call_later` 则会被忘记。如果某件事必须在特定时间发生，就把时间保存在状态里，并在 `on_start` 中设置定时器：

```python
@module.on_start
def resume(step):
    if step.state and step.state["remindAt"]:
        module.call_later(max(0, step.state["remindAt"] - time.time()), remind)
```

`on_start` 处理函数在每个进程中运行一次，早于其他所有处理函数。

## 耗时的工作

处理函数运行期间，模块不做别的事。这没有关系：其他模块不受影响，处理函数也没有时间限制。如果模块需要保持响应，或者要同时做几件事，就使用 `in_background`。工作会在另一个线程上运行，它的结果会成为一个步骤。

进程一旦结束，后台的工作就丢了。所以要先在一个步骤里把任务从输入端口移入状态，并在启动时重新开始没有完成的任务：

<!-- file: examples/packages/wordcount/main.py -->
```python
def start(ref, text):
    module.in_background(lambda: count(text), lambda step, result: done(step, ref, result.result()))


def done(step, ref, words):
    step.state["finished"].append(words)
    del step.state["jobs"][ref]


@module.on_start
def resume(step):
    step.state = step.state or {"jobs": {}, "finished": []}
    for ref, text in step.state["jobs"].items():
        start(ref, text)


@module.on_message("text")
def accept(step):
    if len(step.state["jobs"]) >= module.values["parallel"]:
        step.keep()
        return
    text = " ".join(step.message.data.values())
    step.state["jobs"][step.message.ref] = text
    start(step.message.ref, text)


@module.on_writable("count")
def report(step):
    if step.state["finished"]:
        step.send("count", {"words": step.state["finished"].pop(0)})
```

注意其中对任务数量的限制。没有它，状态会不断增长，直到超出上限。同时运行的任务谁先结束并不一定，所以结果的顺序不是消息的顺序。完整程序见 [examples/packages/wordcount](../examples/packages/wordcount/main.py)。

`call_soon(handler)` 可以把你自己的线程中的事件（例如从套接字收到的消息）变成一个步骤。它可以在任何线程上调用。

## 附件

**附件**（attachment）是放不进一条消息的内容，例如图片，最大 1 GiB。在收发附件的端口上列出格式 `bytes/1`：

```python
from dolly_module import BYTES, Module

module = Module(inputs={"photo": ["json", BYTES]}, outputs={"small": ["json", BYTES]})


@module.on_message("photo", sends="small")
def shrink(step):
    image = step.message.data["image"]              # 类型是 Attachment
    smaller = module.store_attachment(resize(image.read()))
    step.send("small", {"image": smaller})
```

消息里传递的只是代表这份内容的一段文字，叫作**句柄**（handle）。无论有多少模块接收，Dolly 都只保存一份内容，并在没有人再需要时删除它。

只要消息还在等待处理，就可以读取它带来的附件。如果以后还要用，就**持有**（hold）它，并记在状态里：

```python
@module.on_message("cover", sends=None)
def keep_cover(step):
    if step.state and step.state["cover"]:
        step.release(step.state["cover"])
    step.hold(step.message.data["cover"])
    step.state = {"cover": step.message.data["cover"]}
```

以后用 `module.attachment(step.state["cover"]).read()` 读取内容，重启之后也可以。后台工作必须在步骤结束之前读完附件，或者持有它。

如果进程在发送或持有之前就结束了，刚存入的附件会丢失。这没有害处，因为那个步骤同样没有发生。

## 动作

**动作**（action）是运行实例的人可以要求模块去做的事，例如清空缓存。在[清单](files.md#actions)里声明它，并编写处理函数：

```python
@module.on_action("recount")
def recount(step):
    step.state = {"total": count_from(step.action.values["from"])}
```

步骤保存时，动作就算完成，而且恰好完成一次。如果进程在那之前结束，处理函数会再次运行。动作只适合特殊情况：日常工作的内容应当以消息的形式到达，固定不变的内容应当写成参数。

操作者运行 `dolly instance action 实例 模块 recount --set from=3`。

## Dolly 之外的影响

Dolly 保证每个步骤**在 Dolly 的数据中**恰好生效一次，但它收不回一封已经寄出的邮件。如果邮件已经发出、步骤还没有保存，进程就结束了，那么处理函数会再次运行，邮件也会再发一次。

有三种应对方式：

1. **允许重复。** 适用于重复也无害的情况，例如写同一个文件、设置某个值。
2. **让对方识别重复。** 同一条消息无论送达几次，`step.message.ref` 都相同。许多服务可以接受这样的去重键。
3. **先记录意图。** 第一个步骤保存“准备发送第 17 封邮件”，然后发送邮件，再用另一个步骤保存“已发送”。如果程序启动时发现只有意图而没有结果，它就不知道当时发生了什么。这时必须去问对方或者问人，而不是猜。

## 参数

在清单的 `fields` 里声明参数，每个参数都要有默认值。模板可以设置它们，Dolly 会在运行之前检查取值。程序从 `module.values` 里读取。

| 种类 | 例子 |
|---|---|
| `int`，整数 | `{"kind": "int", "min": 1, "max": 1000, "default": 2}` |
| `bool`，是或否 | `{"kind": "bool", "default": true}` |
| `choice`，多选一 | `{"kind": "choice", "options": ["fast", "exact"], "default": "exact"}` |
| `text`，文本 | `{"kind": "text", "maxLength": 200, "default": ""}` |

请给每个参数写上 `description`。参数改变时，模块会以新参数重新启动，所以程序运行期间参数不会变化。

不要用参数传递密码：参数会被保存，也会显示出来。

## 网络服务

模块默认不能访问网络。如果它需要某个服务，就为它声明一个角色，让运行实例的人决定服务在哪里：

<!-- file: examples/packages/tally/dolly-package.json -->
```text
  "services": {"scale": {"protocol": "scale-1", "required": false}}
```

这时 `module.services.get("scale")` 里有 `host` 和 `port`（使用 Unix 套接字时是 `path`），还有 `timeout_ms`；没有绑定服务时则不存在。地址来自[部署文件](services.md)，并且是从你的模块所在位置看过去有效的地址。不要自行退回到猜测的地址，否则用户不会发现用错了服务。

在调用 `run` 之前，从模块内部向所依赖的服务发送一个最小的只读请求并验证响应。可参考[计数模块的做法](services.md#checking-a-service-at-startup)。进程需要在启动后 20 秒内向 Dolly 完成自我介绍，探测时要给这一步留出时间。

超时应当覆盖整个操作，包括域名解析。如果服务没有响应，就抛出错误。消息会留在原处，模块会在停顿片刻后重启并再次尝试。

如果事先无法知道地址（例如网页爬虫），可以在清单中写 `"network": true`。这样的模块只有在用户允许它使用整个网络时才会运行，很多人不会允许，所以能不用就不用。

## 文件夹、密钥与监听地址

模块自身文件之外的其他东西也用同样的方式获得：清单中写出角色，由[部署文件](confinement.md)决定它对应什么。

```json
{
  "folders": {"photos": {"write": false, "required": true, "description": "Pictures to sort"}},
  "secrets": {"token": {"required": true, "description": "Key for the album service"}},
  "listeners": {"web": {"protocol": "http", "required": false}}
}
```

| | Python | JavaScript | Rust |
|---|---|---|---|
| 文件夹的路径 | `module.folders["photos"]` | `module.folders.photos` | `module.config().folders["photos"]` |
| 密钥的文字 | `module.secrets["token"]` | `module.secrets.token` | `module.secret("token")` |
| 接受连接的套接字 | `module.listeners["web"]` | `server.listen(module.listeners.web)` | `module.listener("web")` |

没有写 `required` 的角色可能不存在。只申请模块确实需要的东西，因为安装时会把清单列给用户看。说明文字可以帮助用户选对文件夹或密钥。

不要打印或发送密钥，也不要把它放进状态。模块重启期间监听地址仍然接受连接，客户端只需等待，不会失败。

## 文件与日志

- 工作目录（同时也是 `HOME`）只属于这个模块，会一直保留。`TMPDIR` 用于临时文件。
- 包所在的目录不能写入。用户的其他文件对你的模块来说并不存在，见[模块看到什么](confinement.md#what-a-module-sees)（英文）。
- 你打印的内容都会进入模块的日志。Rust 中请使用 `eprintln!`，因为那里的标准输出用于传输协议。日志限速为每秒 16 KiB，大约保留 2 MiB。
- 环境变量几乎是空的，不要依赖你的命令行环境里的变量。
- 你启动的进程会随模块一起结束。

## 出错时会发生什么

| 情况 | 结果 |
|---|---|
| 处理函数抛出错误 | 进程结束，这个步骤什么也不保存。0.25 秒后重新启动，再次出错则是 0.5 秒后 |
| 一分钟内出错三次 | 模块被隔离：保持停用，直到有人运行 `dolly instance restart-module`，或者重新启动实例。它的消息原地等待，其他模块继续工作 |
| 模块调用 `module.stop()` | 模块正常完成，在实例下次启动之前保持停止。按需启动的模块在有消息到达时会再次启动 |
| 程序以其他方式结束 | 视为出错 |
| 用户停止实例 | 运行 `on_stop` 处理函数。五秒之后，进程会被强制终止 |

不必为了让程序活下去而捕获错误。但如果同一条消息每次都会引发同样的错误，例如缺少某个条目，就应当捕获，否则这条消息会堵住模块。决定如何处理它，例如发送到名为 `rejected` 的输出端口，然后把它消费掉。

崩溃之后不会调用 `on_stop`，不要把重要的事情放在那里。

## 发布与更新包

包就是一个目录，用什么方式发布都可以。用户用 `dolly package install 目录` 安装，Dolly 会复制一份。包必须自带所需的一切：Python 和 JavaScript 包要包含用到的库；Rust 等编译型语言要为每个平台发布构建结果。

`release` 的形式是 `1.2.3`。已安装的版本永远不变，内容不同就要用新的版本号。实例一直使用创建时的版本，直到有人更改它。

`stateFormat` 是状态结构的版本。Dolly 只允许实例切换到这个数字相同的版本。所以新版本应当能读懂旧版本的状态：可以增加条目，并在缺少时使用默认值。如果做不到，就增大 `stateFormat`，用户就必须换用一个新的模块，从头开始。

删除或重命名端口、参数会破坏已有的模板。增加端口或参数则不会，只要参数有默认值，端口不连接也能工作。

## 各语言的写法

| Python | JavaScript | Rust |
|---|---|---|
| `Module(inputs=…, outputs=…)` | `new Module({ inputs, outputs })` | `Module::new(&[…], &[…])?` |
| `@module.on_message("x", sends="y")` | `module.onMessage("x", { sends: "y" }, fn)` | `module.on_message("x", Some("y"), fn)` |
| `@module.on_writable("y")` | `module.onWritable("y", fn)` | `module.on_writable("y", fn)` |
| `@module.on_start`、`on_stop` | `module.onStart(fn)`、`onStop` | `module.on_start(fn)`、`on_stop` |
| `@module.every(60)` | `module.every(60, fn)` | `module.every(Duration, fn)` |
| `module.call_later(5, fn)` | `module.callLater(5, fn)` | `module.remote().call_later(Duration, fn)` |
| `module.in_background(work, then)` | `module.inBackground(work, then)` | `module.remote().in_background(work, then)` |
| `module.connected("y")`、`module.stop()` | 相同 | `module.is_connected("y")`、`module.remote().stop()` |
| `step.state`、`step.message`、`step.send`、`step.keep()` | 相同 | 相同，其中 `step.message()` 是方法 |
| `@module.on_action("name")`、`step.action.values` | `module.onAction("name", fn)`，相同 | `module.on_action("name", None, fn)`、`step.action().values` |
| `step.message.data["image"].read()` | `await step.message.data.image.read()` | `step.attachment("image")?.read()?` |
| `module.store_attachment(contents)` | `await module.storeAttachment(contents)` | `step.remote().store_attachment(&contents)?` |
| `step.hold(a)`、`step.release(a)` | 相同 | `step.hold(&a)`、`step.release(handle)` |
| `module.attachment(handle)` | 相同 | `step.remote().attachment(&handle)` |

在 JavaScript 中，处理函数可以是 `async`，步骤在它的 Promise 完成时结束。在 Rust 中，处理函数返回 `Result`，返回错误的效果如上所述；在处理函数内部可以通过 `step.remote()` 使用定时器和后台工作。三个开发库都通过同一组[测试](../conformance/sdk/cases)。

**按需启动**的模块（在清单的 `run` 中写 `"start": "on-demand"`）在无事可做时没有进程。消息到达时 Dolly 会启动它，空闲五秒后开发库会让它结束。很少用到的模块适合这种方式。没有运行的时候，它无法等待定时器或网络连接。

## 限制

| | |
|---|---|
| 一条消息 | JSON 编码后 256 KiB，512 个条目 |
| 状态 | JSON 编码后 256 KiB |
| 附件 | 1 GiB，一个模块最多持有 256 个 |
| 嵌套 | 32 层 |
| 端口 | 输入和输出各 32 个 |
| 一个输出或输入端口的队列 | 8 条消息或 1 MiB，模板可以另行规定 |
| 包 | 20 000 个文件，512 MiB，不能有符号链接 |

更大的数据请使用[附件](#附件)。

## 检查清单

- [ ] `dolly module check` 和 `dolly module test` 都通过。
- [ ] 有一个测试用例在中途强制终止进程：`{"restart": {"kill": true}}`。
- [ ] 状态中的每个列表和字典都有数量上限。
- [ ] 格式不对的消息会被消费掉，而不是无休止地重试。
- [ ] 对 Dolly 之外的影响要么可以重复，要么有记录。
- [ ] 包和参数都有说明文字。
- [ ] 参数、状态和日志里都没有密码。只有原样打印的[密钥](#文件夹密钥与监听地址)才会在日志里被遮住。

Dolly 会把模块与用户的其他文件和网络隔离开，见[模块能做什么](confinement.md)（英文）。
