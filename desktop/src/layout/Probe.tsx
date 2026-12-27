import { ErrorBoundary, mount, signal, Text, View } from "nsh";
import { DockArea, Input, type DockAreaLayout } from "nsh/base";

function Broken(): never {
  throw new Error("broken panel");
}

function Probe() {
  const layout = signal<DockAreaLayout>({
    center: { type: "split", axis: "horizontal", children: [
      { type: "tabs", panels: ["editor"] },
      { type: "tabs", panels: ["one", "two"] },
    ] },
  });
  const value = signal("");
  const changes = signal(0);
  return (
    <View class="flex-1">
      <Text>{`host ${changes()} ${value()}`}</Text>
      <DockArea class="flex-1" compact={false} layout={layout()}
        onLayoutChange={e => {
          layout.set(e.layout);
          changes.update(n => n + 1);
        }}
        renderPanel={({ id }) => {
          if (id === "editor") return <Input testID="editor-input" value={value()}
            onChange={e => value.set(e.value)}
            onCompositionChange={e => {
              if (e.composing) layout.update(dock => ({ ...dock,
                right: { layout: { type: "tabs", panels: ["extra"] } },
              }));
            }} />;
          if (id === "two") return <ErrorBoundary fallback={() => <Text>caught</Text>}>
            <Broken />
          </ErrorBoundary>;
          return <Text>{`panel ${id}`}</Text>;
        }} />
    </View>
  );
}

mount(Probe);
