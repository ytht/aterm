# ATerm 脚本说明

菜单栏 **脚本 → 执行脚本** 选择 `.js` / `.vbs` / `.wsf` 文件执行，脚本引擎为 Windows 自带的 Windows 脚本宿主（WSH，`cscript.exe`，不弹控制台窗口）；**脚本 → 停止脚本** 可结束正在运行的脚本。

脚本内建全局对象 `ATerm`。

## 1. ATerm 对象

### 属性

| 属性 | 读写 | 说明 |
|---|---|---|
| `CurrentWindow` | R | 返回当前标签页的 Window 对象 |
| `Count` | R | 当前标签页总数 |
| `StatusText` | RW | 取得或设置状态栏文本 |

### 方法

| 方法 | 说明 |
|---|---|
| `Windows(Id)` | 返回第 `Id+1` 个标签页的 Window 对象（`Id` 从 0 开始） |
| `GetDir()` | 返回 ATerm 所在目录 |
| `Delay(nMilliseconds)` | 延时指定毫秒 |

### 事件

`ATerm_OnHeartbeat` —— 心跳事件，每秒调用一次。脚本中定义同名过程/函数即可生效：

```vbscript
' VBScript
Sub ATerm_OnHeartbeat()
    ...
End Sub
```

```js
// JScript
function ATerm_OnHeartbeat() {
    ...
}
```

- 未定义时脚本执行完即结束；定义后脚本会一直循环调用该事件，直到脚本内 `WScript.Quit` 或通过「停止脚本」/ `Ctrl+Shift+T` 结束。
- 事件处理中抛出的错误会终止脚本并显示错误信息。

## 2. Window 对象

### 属性

| 属性 | 读写 | 说明 |
|---|---|---|
| `Id` | R | 标签页序号（从 0 开始） |
| `BBSType` | R | BBS 类型；ATerm 不做 BBS 类型识别，固定返回 `-1`（非 BBS 连接） |
| `FontSize` | RW | 该标签页字体尺寸 |
| `SessionName` | R | 连接名 |
| `HostAddress` | R | 主机地址 |
| `HostPort` | R | 主机端口 |
| `HostProtocol` | R | 连接协议：`0` Telnet，`2` SSH2 |

### 方法

| 方法 | 说明 |
|---|---|
| `GetBuffer(nLine)` | 取得屏幕上某一行（0 based index，行尾空格已去掉） |
| `SendData(str)` | 发送一个字符串（按站点编码/输入内码转换） |
| `SendConvertedData(str)` | 发送经过转换的字符串，字符串中所有以 `^` 打头的部分会转换成对应的 ASCII 码，如 `"^C"` 转换成 `chr(3)` |
| `IsConnected()` | 测试主机是否已连接 |
| `Reconnect()` | 重新连接到主机，与菜单栏上对应按钮功能一样 |
| `Disconnect()` | 断开到主机的连接，与菜单栏上对应按钮功能一样 |
| `GetCursorX()` | 取得光标的 x 坐标 |
| `GetCursorY()` | 取得光标的 y 坐标 |
| `GetSelectText()` | 取得窗口选择的文本 |

## 3. 说明

- 支持 `js` / `vbs` / `wsf` 三种脚本；`js` 与 `wsf` 通过 WSF 任务与预置的 VBScript 对象共享全局 `ATerm` 对象，写法与 FTerm 一致。
- 在 WSF 中书写 VBScript 时，逻辑与符号 `&` 需按 XML 规则写成 `&amp;`。
- 脚本编码支持 ANSI/GBK、UTF-8（有无 BOM 均可）与 UTF-16 LE BOM；含中文的 UTF-8 脚本会自动转成 UTF-16 LE 临时副本再交给 WSH，避免被按 ANSI 读取产生乱码。
- 脚本运行期间 ATerm 界面保持响应，可继续操作其他标签页。
- 每次访问 ATerm 对象都是一次同步调用，请勿在脚本中写死循环阻塞。
- `WScript.Echo` 的输出（以及 WSH 错误信息）在脚本结束时用消息框显示。
- 快捷键 `Ctrl+Shift+T` 等同于「脚本 → 停止脚本」：结束所有运行中的脚本，没有则不做任何事。

## 示例（test.js）

```js
var w = ATerm.CurrentWindow;
if (w.IsConnected()) {
    w.SendData("h\r");
    ATerm.Delay(500);
    WScript.Echo(w.GetBuffer(23));
}
ATerm.StatusText = "脚本执行完毕";
```
