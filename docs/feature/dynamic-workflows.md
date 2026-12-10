# 动态工作流与 Rhai 脚本

Status: shipped

用户可以提交一个目标、复用已保存的模板，或编写 Rhai 脚本编排模型和工具调用。每个工作流运行保存自己的计划、步骤结果和效果记录，可在执行期间检查、调整约束、取消或处理需要核对的步骤。

## 计划与模板

初始计划引用当前目标和召回上下文。执行失败、出现新证据或用户改变约束时，planner 可以调整后续步骤。提交前校验计划及约束版本、来源有效性、工具和图结构。已经完成的节点保留执行身份和结果，重规划只调度尚需执行的部分。

模板版本不可变。两个运行即使从同一模板启动，也各自修改计划。经过验证的改进可以另存新模板版本，关联来源运行、原模板和验证结果。通过 `miumiu workflow plan-run --goal '…'` 提交目标，通过 `miumiu workflow graph inspect <run_id>` 查看计划、节点和效果，通过 `miumiu workflow graph constraints <run_id> --expected-revision <n> --constraints '<JSON array>'` 更新约束。

## 脚本扩展

工作流运行时从配置的工作流目录发现 `.rhai` 文件。已启用工作流能力时，可经 daemon 的 `POST /rhai/{name}/run` 运行脚本。脚本使用 `agent(prompt)` 发起模型调用，使用 `tool_call(name, args)` 调用当前作用域内的工具；Rhai 自带的 `call` 用于函数指针。脚本继承执行快照和工具权限。启用记忆能力时，`memory_search(query, limit)` 在脚本的运行作用域内使用与聊天相同的记忆召回。脚本可以通过 `tool_call("context", …)` 写入带来源的记忆。

## 恢复边界

Graph 在驱动或恢复前核对能力摘要和工具快照代次。读操作可重试，幂等写入需要稳定的幂等键，非幂等写入只自动尝试一次。无法确认是否生效的操作保留 `effectUnknown`，等待显式核对。Rhai 脚本作为一个非幂等节点记录；脚本有尚未解决的运行时，重复手工或定时触发会被拦住。

实现见[Rhai 宿主接口](../../src/workflow/rhai_runtime.rs)、[脚本运行入口](../../src/workflow/mod.rs)和[工作流图引擎](../../src/runtime/graph/)。
