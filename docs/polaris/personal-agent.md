# 可定制的本地个人智能体

Status: active

MiuMiu 为同一位用户保管会话、知识和已交办的工作。用户可以通过 Rhai 编排自己的工作流，也可以替换 Rust 插件，改变模型调用、工具或执行循环。判断这个目标是否达成，要看用户能否带着同一份可核对的上下文更换工作方式，并在中断后查明哪些动作已经发生。

## 路线与判断依据

1. 用[本地服务](../feature/local-daemon.md)统一管理会话与执行。不同客户端连接同一个 daemon，关闭窗口后仍可查询已受理的工作。
2. 用[持久上下文](../feature/graph-context.md)跨窗口和会话复用有来源的信息，用[会话多话题](../feature/session-topics.md)在同一会话窗口内经极轻量前置路由并行追踪多个话题、隔离局部检查点与工作区作用域。研究、交易研究和项目管理可以共享相关材料，各次运行分别保存进度、工具结果和权限。需要审阅提案或导入资料库时，使用[证据记忆](../feature/evidence-memory.md)。
3. 用[动态工作流](../feature/dynamic-workflows.md)编排任务，用[插件组合](../feature/plugin-composition.md)替换能力实现。变更运行中的计划时，已经提交的效果应当可查；替换插件后，调用方仍通过同一契约使用能力。
4. 显式交办的[持续工作](../feature/persistent-work.md)拥有独立授权和交付记录。[执行 harness](../feature/execution-harnesses.md)按任务所需能力选择。[macOS 桌面端](../feature/desktop-client.md)使用 NSH TSX 提供多项目会话对话、消息操作与侧边检查视图，CLI 提供本地控制与纯文本对话。

现有持续工作的交付范围是本地研究与受信任项目的编码。外部事件接入、远端交付和根据观察自动接单仍是候选方向，首个平台与自动受理规则均未选定。
