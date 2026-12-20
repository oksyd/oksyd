# oksyd Passkeys for Firefox

扩展只负责把网页的 WebAuthn 请求交给本机 `oksyd-native`。网页来源校验、保险库解锁、用户确认、私钥操作和签名均在本机进程完成。

## 本地联调

在仓库根目录运行：

```bash
cargo build --bins
cargo run -- --install-firefox-integration
mkdir -p target/firefox
(
    cd extensions/firefox || exit 1
    zip -qr -FS ../../target/firefox/oksyd-passkeys-firefox-dev.zip \
        manifest.json background.js content.js webauthn.js icons _locales README.md
)
```

然后打开 Firefox 的 `about:debugging#/runtime/this-firefox`，选择“临时载入附加组件”，
载入 `target/firefox/oksyd-passkeys-firefox-dev.zip`。

Ubuntu 默认的 Firefox Snap 无权直接读取 `/opt` 下的扩展源码目录。文件选择门户只会
授权选中的文件，因此直接选择本目录的 `manifest.json` 会让 Firefox 无法读取相邻的
`background.js`、`content.js` 和 `webauthn.js`。打包 ZIP 将整个扩展放在同一个获授权
文件中，同时保留 Firefox 的沙箱边界。

正式发行必须先通过 Mozilla Add-ons 签名。开发目录或普通 ZIP 不能作为面向用户的生产安装包。

Ubuntu 26 的 Firefox Snap 会通过 WebExtensions XDG Desktop Portal 启动沙箱外的
`oksyd-native`。第一次连接可能出现系统授权窗口；拒绝后扩展会明确终止当前请求，
不会把连接故障伪装成 Firefox 硬件认证器，也不会尝试绕过门户。

## 当前行为

- 显式的 Passkey 注册与登录请求由 oksyd 处理；
- 条件式自动填充交给 Firefox，避免页面加载时弹出保险库解锁窗口；
- 跨来源 iframe 请求交给 Firefox，避免生成错误的 `crossOrigin` 客户端数据；
- 用户可以在授权窗口中主动选择“尝试其他方式”；
- 没有匹配凭据时由 oksyd 明确说明，不会突然打开硬件认证器；
- 页面取消请求时，扩展会断开对应的 Native Messaging 连接。

扩展名称、说明和桥接错误使用 Firefox WebExtension 原生 `_locales` 目录。英语是默认
语言，简体中文与德语分别位于 `_locales/zh_CN` 和 `_locales/de`，由 Firefox 根据浏览器
界面语言自动选择。
