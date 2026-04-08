import { exec } from 'node:child_process';
import { promisify } from 'node:util';

import { getEnvApiKey, getModel, streamSimple } from '@mariozechner/pi-ai';
import type { AssistantMessage, Message } from '@mariozechner/pi-ai';

import type { ResolvedAgentConfig } from './agentConfig.js';
import { normalizeSlashInput } from './slashCommandRouter.js';
import { runPiTurn } from './piSessionHost.js';

const execAsync = promisify(exec);
const DEFAULT_DEV_PROVIDER = 'openrouter';
const DEFAULT_DEV_MODEL = 'qwen/qwen3-coder:free';
const MAX_TRANSCRIPT_ENTRIES = 200;
const OPENROUTER_REFERRER = 'https://miumiu.local';
const OPENROUTER_TITLE = 'miumiu';

export interface ChatTuiRuntimeDefaults {
  appName: 'miumiu';
  runtimeRoot: string;
  initialMessage?: string;
  footerHint?: string;
}

interface CreateChatTuiLauncherOptions {
  agentConfig?: Partial<Pick<ResolvedAgentConfig, 'initialMessage' | 'sessionName' | 'model' | 'provider' | 'tools'>>;
  runtimeDefaults: ChatTuiRuntimeDefaults;
}

function resolveChatTuiLaunchConfig({
  agentConfig,
  runtimeDefaults
}: Pick<CreateChatTuiLauncherOptions, 'agentConfig' | 'runtimeDefaults'>): {
  initialMessage: ChatTuiRuntimeDefaults['initialMessage'];
  sessionName: string;
  provider: string;
  model: string;
  tools: string[];
} {
  return {
    initialMessage: agentConfig?.initialMessage ?? runtimeDefaults.initialMessage,
    sessionName: agentConfig?.sessionName ?? runtimeDefaults.appName,
    provider: agentConfig?.provider ?? DEFAULT_DEV_PROVIDER,
    model: agentConfig?.model ?? DEFAULT_DEV_MODEL,
    tools: agentConfig?.tools ?? []
  };
}

function buildSystemPrompt(): string {
  return [
    'You are miumiu, a personal terminal agent.',
    'You are not a coding-agent-branded assistant.',
    'Be concise, practical, and proactive.',
    'When tool output is provided, interpret it and answer the user clearly.',
    'If the user asks for shell or file operations, keep guidance safe and local-first.'
  ].join(' ');
}

function buildMemoryContext(audit: ReturnType<typeof runPiTurn>['audit']): string | undefined {
  if (audit.length === 0) {
    return undefined;
  }

  const lines = audit.map((entry) => `- ${entry.memoryId} [${entry.tier}] ${entry.retrievalReason}`);
  return ['Retrieved memory hints:', ...lines].join('\n');
}

function createUserMessage(text: string): Message {
  return {
    role: 'user',
    content: text,
    timestamp: Date.now()
  };
}

function extractAssistantText(message: AssistantMessage): string {
  const chunks = message.content.flatMap((item) => {
    if (item.type === 'text') {
      return [item.text];
    }
    if (item.type === 'thinking' && !item.redacted) {
      return [];
    }
    return [];
  });

  return chunks.join('').trim();
}

function buildOpenRouterHeaders(provider: string): Record<string, string> | undefined {
  if (provider !== 'openrouter') {
    return undefined;
  }

  return {
    'HTTP-Referer': OPENROUTER_REFERRER,
    'X-Title': OPENROUTER_TITLE,
  };
}

async function streamWithModel({
  history,
  inputText,
  audit,
  provider,
  modelId
}: {
  history: Message[];
  inputText: string;
  audit: ReturnType<typeof runPiTurn>['audit'];
  provider: string;
  modelId: string;
}): Promise<{ stream: ReturnType<typeof streamSimple>; messages: Message[] }> {
  const apiKey = getEnvApiKey(provider);

  if (!apiKey) {
    throw new Error(`No API key configured for provider "${provider}". For OpenRouter dev mode, set OPENROUTER_API_KEY.`);
  }

  const model = getModel(provider as never, modelId as never);
  const memoryContext = buildMemoryContext(audit);
  const messageText = memoryContext ? `${memoryContext}\n\nUser request:\n${inputText}` : inputText;
  const messages = [...history, createUserMessage(messageText)];

  return {
    stream: streamSimple(model, {
      systemPrompt: buildSystemPrompt(),
      messages
    }, {
      apiKey,
      reasoning: 'low',
      maxTokens: 1200,
      headers: buildOpenRouterHeaders(provider)
    }),
    messages
  };
}

function ansi(code: string, text: string): string {
  return `\x1b[${code}m${text}\x1b[0m`;
}

function truncateMiddle(value: string, maxLen: number): string {
  if (value.length <= maxLen) {
    return value;
  }
  const half = Math.max(1, Math.floor((maxLen - 3) / 2));
  return `${value.slice(0, half)}...${value.slice(value.length - half)}`;
}

export function createChatTuiLauncher({
  agentConfig,
  runtimeDefaults
}: CreateChatTuiLauncherOptions): () => Promise<void> {
  return async function launchChatTui(): Promise<void> {
    const resolved = resolveChatTuiLaunchConfig({ agentConfig, runtimeDefaults });
    const toolsEnabledByDefault = resolved.tools.includes('bash') || resolved.tools.includes('grep') || resolved.tools.includes('ls') || resolved.tools.includes('read') || resolved.tools.includes('write');
    let toolsEnabled = toolsEnabledByDefault;
    const messageHistory: Message[] = [];
    let lastUsageSummary = '';
    let activeProvider = resolved.provider;
    let activeModel = resolved.model;

    // Use pi-tui if available; otherwise fallback to a simple loop appended to the terminal
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const piTui: any = await import('@mariozechner/pi-tui');
    const { TUI, Text, Markdown, Loader, Spacer, Container, Editor, ProcessTerminal, matchesKey } = piTui ?? {};

    if (TUI && Text && Markdown && Loader && Spacer && Container && Editor && ProcessTerminal) {
      const terminal = new ProcessTerminal();
      const tui = new TUI(terminal);

      // Transcript container (scrolls naturally with the terminal viewport).
      const transcript = new Container();
      tui.addChild(transcript);
      // Reserve space so the bottom overlays (editor + footer) don't cover the last messages.
      // This is intentionally simple and stable, similar to pi's fixed editor layout.
      tui.addChild(new Spacer(10));

      // Initial header message (optional)
      if (resolved.initialMessage) {
        transcript.addChild(new Markdown(resolved.initialMessage, 1, 0, {
          heading: (s: string) => ansi('1', s),
          link: (s: string) => ansi('36', s),
          linkUrl: (s: string) => ansi('2', s),
          code: (s: string) => ansi('33', s),
          codeBlock: (s: string) => s,
          codeBlockBorder: (s: string) => ansi('2', s),
          quote: (s: string) => ansi('2', s),
          quoteBorder: (s: string) => ansi('2', s),
          hr: (s: string) => ansi('2', s),
          listBullet: (s: string) => ansi('2', s),
          bold: (s: string) => ansi('1', s),
          italic: (s: string) => ansi('3', s),
          strikethrough: (s: string) => ansi('9', s),
          underline: (s: string) => ansi('4', s),
          codeBlockIndent: '  '
        }));
      }

      // Footer status overlay (non-capturing, bottom-center, full width)
      const renderStatus = () => {
        const modelLabel = `${activeProvider}/${truncateMiddle(activeModel, 40)}`;
        const toolsLabel = `Tools:${toolsEnabled ? 'ON' : 'OFF'}`;
        const usageLabel = lastUsageSummary ? `  ${lastUsageSummary}` : '';
        return `(${resolved.sessionName})  ${modelLabel}  |  ${toolsLabel}  |  /help  /tools on|off  /model <id>  /exit${usageLabel}`;
      };
      const footerText = new Text(renderStatus(), 1, 0);
      tui.showOverlay(footerText, {
        anchor: 'bottom-center',
        width: '100%',
        margin: { top: 0, right: 0, bottom: 0, left: 0 },
        nonCapturing: true
      });

      // Editor overlay (captures focus, fixed at bottom like pi).
      const selectListTheme = {
        selectedPrefix: (s: string) => ansi('36', s),
        selectedText: (s: string) => ansi('1', s),
        description: (s: string) => ansi('2', s),
        scrollInfo: (s: string) => ansi('2', s),
        noMatch: (s: string) => ansi('2', s),
      };
      const borderIdle = (s: string) => ansi('2', s);
      const borderBusy = (s: string) => ansi('36', s);
      const editor = new Editor(tui, {
        borderColor: borderIdle,
        selectList: selectListTheme
      });
      editor.disableSubmit = false;

      tui.showOverlay(editor, {
        anchor: 'bottom-center',
        width: '100%',
        maxHeight: '35%',
        // Leave one row for the footer overlay.
        margin: { top: 0, right: 0, bottom: 1, left: 0 }
      });
      tui.setFocus(editor);

      // Help overlay
      let helpOverlayHandle: { hide(): void } | null = null;
      const showHelpOverlay = (): void => {
        if (helpOverlayHandle) {
          return;
        }
        const help = new Markdown(
          [
            '## miumiu chat',
            '',
            '**Commands**',
            '- `/help` show this help',
            '- `/tools on|off` toggle local ops',
            '- `/model <id>` switch model (provider stays the same)',
            '- `/provider <name>` switch provider (e.g. `openrouter`)',
            '- `/exit` quit',
            '',
            '**Local ops (when Tools: ON)**',
            '- `!<cmd>` run and send stdout to LLM',
            '- `!!<cmd>` run without sending to LLM',
            '',
            '**Dev defaults**',
            `- provider: \`${DEFAULT_DEV_PROVIDER}\``,
            `- model: \`${DEFAULT_DEV_MODEL}\``,
            `- env key: \`OPENROUTER_API_KEY\``,
            '',
            '_Press Esc to close._'
          ].join('\n'),
          1,
          0,
          {
            heading: (s: string) => ansi('1', s),
            link: (s: string) => ansi('36', s),
            linkUrl: (s: string) => ansi('2', s),
            code: (s: string) => ansi('33', s),
            codeBlock: (s: string) => s,
            codeBlockBorder: (s: string) => ansi('2', s),
            quote: (s: string) => ansi('2', s),
            quoteBorder: (s: string) => ansi('2', s),
            hr: (s: string) => ansi('2', s),
            listBullet: (s: string) => ansi('2', s),
            bold: (s: string) => ansi('1', s),
            italic: (s: string) => ansi('3', s),
            strikethrough: (s: string) => ansi('9', s),
            underline: (s: string) => ansi('4', s),
            codeBlockIndent: '  '
          }
        );
        helpOverlayHandle = tui.showOverlay(help, {
          anchor: 'center',
          width: '85%',
          maxHeight: '70%',
        });
        tui.requestRender();
      };
      const hideHelpOverlay = (): void => {
        if (!helpOverlayHandle) {
          return;
        }
        helpOverlayHandle.hide();
        helpOverlayHandle = null;
        tui.requestRender();
      };
      if (typeof tui.addInputListener === 'function' && typeof matchesKey === 'function') {
        tui.addInputListener((data: string) => {
          if (!helpOverlayHandle) {
            return undefined;
          }
          if (matchesKey(data, 'escape')) {
            hideHelpOverlay();
            return { consume: true };
          }
          return undefined;
        });
      }

      editor.onSubmit = async (text: string) => {
        const trimmed = text.trim();
        if (!trimmed) {
          return;
        }
        if (trimmed === '/exit' || trimmed === '/quit') {
          tui.stop();
          return;
        }
        if (trimmed === '/help') {
          showHelpOverlay();
          return;
        }
        if (trimmed.startsWith('/tools ')) {
          const val = trimmed.split(/\s+/)[1];
          toolsEnabled = val === 'on';
          // Ephemeral confirmation in the stream
          transcript.addChild(new Text(`(tools ${toolsEnabled ? 'enabled' : 'disabled'})`, 1, 0));
          // Update footer
          footerText.setText(renderStatus());
          tui.requestRender();
          return;
        }
        if (trimmed.startsWith('/model ')) {
          const nextModel = trimmed.slice('/model '.length).trim();
          if (!nextModel) {
            transcript.addChild(new Text('error: missing model id', 1, 0));
          } else {
            activeModel = nextModel;
            transcript.addChild(new Text(`(model set to ${activeProvider}/${activeModel})`, 1, 0));
            footerText.setText(renderStatus());
          }
          tui.requestRender();
          return;
        }
        if (trimmed.startsWith('/provider ')) {
          const nextProvider = trimmed.slice('/provider '.length).trim();
          if (!nextProvider) {
            transcript.addChild(new Text('error: missing provider', 1, 0));
          } else {
            activeProvider = nextProvider;
            transcript.addChild(new Text(`(provider set to ${activeProvider})`, 1, 0));
            footerText.setText(renderStatus());
          }
          tui.requestRender();
          return;
        }

        // Shell passthrough when enabled
        if (toolsEnabled && (trimmed.startsWith('!') || trimmed.startsWith('!!'))) {
          const sendOutput = trimmed.startsWith('!');
          const cmd = trimmed.replace(/^!+/, '').trim();
          try {
            const { stdout, stderr } = await execAsync(cmd, { maxBuffer: 10 * 1024 * 1024 });
            transcript.addChild(new Text(`$ ${cmd}`, 1, 0));
            if (stdout) transcript.addChild(new Text(stdout.trimEnd(), 1, 0));
            if (stderr) transcript.addChild(new Text(stderr.trimEnd(), 1, 0));
            if (sendOutput) {
              const normalized = normalizeSlashInput(stdout.slice(0, 4000)); // cap
              const turn = runPiTurn(normalized);
              const userText = `Interpret this shell output from "${cmd}":\n\n${turn.text}`;
              transcript.addChild(new Text(`you: ${userText}`, 1, 0));

              editor.disableSubmit = true;
              editor.borderColor = borderBusy;
              footerText.setText(renderStatus());
              tui.requestRender();

              const loader = new Loader(tui, (s: string) => ansi('36', s), (s: string) => ansi('2', s), 'thinking');
              loader.start();
              transcript.addChild(loader);

              const { stream } = await streamWithModel({
                history: messageHistory,
                inputText: userText,
                audit: turn.audit,
                provider: activeProvider,
                modelId: activeModel
              });

              let assistantMarkdown: InstanceType<typeof Markdown> | null = null;
              let acc = '';
              for await (const event of stream) {
                if (event.type === 'text_delta') {
                  acc += event.delta;
                  if (!assistantMarkdown) {
                    loader.stop();
                    transcript.removeChild(loader);
                    assistantMarkdown = new Markdown(acc, 1, 0, {
                      heading: (s: string) => ansi('1', s),
                      link: (s: string) => ansi('36', s),
                      linkUrl: (s: string) => ansi('2', s),
                      code: (s: string) => ansi('33', s),
                      codeBlock: (s: string) => s,
                      codeBlockBorder: (s: string) => ansi('2', s),
                      quote: (s: string) => ansi('2', s),
                      quoteBorder: (s: string) => ansi('2', s),
                      hr: (s: string) => ansi('2', s),
                      listBullet: (s: string) => ansi('2', s),
                      bold: (s: string) => ansi('1', s),
                      italic: (s: string) => ansi('3', s),
                      strikethrough: (s: string) => ansi('9', s),
                      underline: (s: string) => ansi('4', s),
                      codeBlockIndent: '  '
                    });
                    transcript.addChild(assistantMarkdown);
                  } else {
                    assistantMarkdown.setText(acc);
                  }
                  tui.requestRender();
                }
              }
              const assistantMessage = await stream.result();
              const finalText = extractAssistantText(assistantMessage);
              if (assistantMarkdown) {
                assistantMarkdown.setText(finalText || acc || '(empty model response)');
              } else {
                loader.stop();
                transcript.removeChild(loader);
                transcript.addChild(new Markdown(finalText || '(empty model response)', 1, 0, {
                  heading: (s: string) => ansi('1', s),
                  link: (s: string) => ansi('36', s),
                  linkUrl: (s: string) => ansi('2', s),
                  code: (s: string) => ansi('33', s),
                  codeBlock: (s: string) => s,
                  codeBlockBorder: (s: string) => ansi('2', s),
                  quote: (s: string) => ansi('2', s),
                  quoteBorder: (s: string) => ansi('2', s),
                  hr: (s: string) => ansi('2', s),
                  listBullet: (s: string) => ansi('2', s),
                  bold: (s: string) => ansi('1', s),
                  italic: (s: string) => ansi('3', s),
                  strikethrough: (s: string) => ansi('9', s),
                  underline: (s: string) => ansi('4', s),
                  codeBlockIndent: '  '
                }));
              }

              messageHistory.push(createUserMessage(userText));
              messageHistory.push(assistantMessage);
              if (messageHistory.length > MAX_TRANSCRIPT_ENTRIES) {
                messageHistory.splice(0, messageHistory.length - MAX_TRANSCRIPT_ENTRIES);
              }

              lastUsageSummary = `tok=${assistantMessage.usage.totalTokens} cost=${assistantMessage.usage.cost.total.toFixed(4)}`;
              footerText.setText(renderStatus());
              editor.disableSubmit = false;
              editor.borderColor = borderIdle;
              tui.requestRender();
            }
          } catch (error) {
            transcript.addChild(new Text(`bash error: ${error instanceof Error ? error.message : String(error)}`, 1, 0));
          }
          tui.requestRender();
          return;
        }

        // Normal conversation turn
        const normalized = normalizeSlashInput(trimmed);
        transcript.addChild(new Text(`you: ${trimmed}`, 1, 0));
        try {
          const turn = runPiTurn(normalized);

          editor.disableSubmit = true;
          editor.borderColor = borderBusy;
          footerText.setText(renderStatus());
          tui.requestRender();

          const loader = new Loader(tui, (s: string) => ansi('36', s), (s: string) => ansi('2', s), 'thinking');
          loader.start();
          transcript.addChild(loader);

          const { stream } = await streamWithModel({
            history: messageHistory,
            inputText: turn.text,
            audit: turn.audit,
            provider: activeProvider,
            modelId: activeModel
          });

          let assistantMarkdown: InstanceType<typeof Markdown> | null = null;
          let acc = '';
          for await (const event of stream) {
            if (event.type === 'text_delta') {
              acc += event.delta;
              if (!assistantMarkdown) {
                loader.stop();
                transcript.removeChild(loader);
                assistantMarkdown = new Markdown(acc, 1, 0, {
                  heading: (s: string) => ansi('1', s),
                  link: (s: string) => ansi('36', s),
                  linkUrl: (s: string) => ansi('2', s),
                  code: (s: string) => ansi('33', s),
                  codeBlock: (s: string) => s,
                  codeBlockBorder: (s: string) => ansi('2', s),
                  quote: (s: string) => ansi('2', s),
                  quoteBorder: (s: string) => ansi('2', s),
                  hr: (s: string) => ansi('2', s),
                  listBullet: (s: string) => ansi('2', s),
                  bold: (s: string) => ansi('1', s),
                  italic: (s: string) => ansi('3', s),
                  strikethrough: (s: string) => ansi('9', s),
                  underline: (s: string) => ansi('4', s),
                  codeBlockIndent: '  '
                });
                transcript.addChild(new Text('miumiu:', 1, 0));
                transcript.addChild(assistantMarkdown);
              } else {
                assistantMarkdown.setText(acc);
              }
              tui.requestRender();
            }
          }
          const assistantMessage = await stream.result();
          const finalText = extractAssistantText(assistantMessage);
          if (assistantMarkdown) {
            assistantMarkdown.setText(finalText || acc || '(empty model response)');
          } else {
            loader.stop();
            transcript.removeChild(loader);
            transcript.addChild(new Text('miumiu:', 1, 0));
            transcript.addChild(new Markdown(finalText || '(empty model response)', 1, 0, {
              heading: (s: string) => ansi('1', s),
              link: (s: string) => ansi('36', s),
              linkUrl: (s: string) => ansi('2', s),
              code: (s: string) => ansi('33', s),
              codeBlock: (s: string) => s,
              codeBlockBorder: (s: string) => ansi('2', s),
              quote: (s: string) => ansi('2', s),
              quoteBorder: (s: string) => ansi('2', s),
              hr: (s: string) => ansi('2', s),
              listBullet: (s: string) => ansi('2', s),
              bold: (s: string) => ansi('1', s),
              italic: (s: string) => ansi('3', s),
              strikethrough: (s: string) => ansi('9', s),
              underline: (s: string) => ansi('4', s),
              codeBlockIndent: '  '
            }));
          }

          messageHistory.push(createUserMessage(trimmed));
          messageHistory.push(assistantMessage);
          if (messageHistory.length > MAX_TRANSCRIPT_ENTRIES) {
            messageHistory.splice(0, messageHistory.length - MAX_TRANSCRIPT_ENTRIES);
          }

          lastUsageSummary = `tok=${assistantMessage.usage.totalTokens} cost=${assistantMessage.usage.cost.total.toFixed(4)}`;
          footerText.setText(renderStatus());
          editor.disableSubmit = false;
          editor.borderColor = borderIdle;
          tui.requestRender();
        } catch (error) {
          const msg = error instanceof Error ? error.message : String(error);
          transcript.addChild(new Text(`error: ${msg}`, 1, 0));
          editor.disableSubmit = false;
          editor.borderColor = borderIdle;
          footerText.setText(renderStatus());
        }
        tui.requestRender();
      };
      tui.start();
      return;
    }

    // Fallback should rarely trigger if pi-tui is installed
    // eslint-disable-next-line no-console
    console.log(resolved.initialMessage ?? '');
    // eslint-disable-next-line no-console
    console.log(`(${resolved.sessionName}) Type /exit to quit.`);
  };
}
