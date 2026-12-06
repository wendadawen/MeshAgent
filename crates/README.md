# crates

项目的核心后台和底层能力，分为 5 个部分：

- `protocol`：后台与客户端共用的消息格式
- `transport`：网络连接与消息收发
- `providers`：各家编程助手接入
- `connector`：客户端连接管理与断线重连
- `server`：Hub 后台主服务
