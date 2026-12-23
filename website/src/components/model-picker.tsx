import { Autocomplete } from "@base-ui/react/autocomplete";
import { Combobox } from "@base-ui/react/combobox";
import { DynamicCodeBlock } from "fumadocs-ui/components/dynamic-codeblock";
import { Check, ChevronsUpDown } from "lucide-react";
import { type ReactNode, useEffect, useId } from "react";
import { useLanguage } from "@/lib/language-choice";
import {
  connectLine,
  customProviderId,
  defaultChoice,
  keyLine,
  type ModelChoice,
  modelRef,
  modelsOf,
  type Protocol,
  type ProviderOption,
  providers,
  providersFor,
  setModelChoice,
  useModelChoice,
} from "@/lib/model-choice";
import { type SwapKind, swapAttribute } from "@/lib/model-swap";

function swapValues(choice: ModelChoice): Record<SwapKind, string> {
  const { provider, reference } = modelRef(choice);
  return {
    model: reference,
    key: keyLine(provider),
    connect: connectLine(provider),
  };
}

export function ModelSwapText({ kind }: { kind: SwapKind }) {
  return <>{swapValues(useModelChoice())[kind]}</>;
}

export function ModelSwap() {
  const choice = useModelChoice();
  useEffect(() => {
    const values = swapValues(choice);
    const apply = () => {
      for (const element of document.querySelectorAll<HTMLElement>(
        `[${swapAttribute}]`,
      )) {
        const value = values[element.dataset.modelSwap as SwapKind];
        if (value && element.textContent !== value) element.textContent = value;
      }
    };
    apply();
    const observer = new MutationObserver(apply);
    observer.observe(document.body, { childList: true, subtree: true });
    return () => observer.disconnect();
  }, [choice]);
  return null;
}

const protocols: { value: Protocol; label: string }[] = [
  { value: "openai", label: "OpenAI-compatible" },
  { value: "anthropic", label: "Anthropic-compatible" },
];

const fieldClass =
  "w-full rounded-lg border bg-fd-background px-3 py-2 text-sm text-fd-foreground outline-none placeholder:text-fd-muted-foreground focus:border-fd-primary";

const popupClass =
  "max-h-72 w-(--anchor-width) overflow-y-auto rounded-lg border bg-fd-popover p-1 text-sm text-fd-popover-foreground shadow-lg";

const itemClass =
  "flex cursor-default items-center gap-2 rounded-md px-2 py-1.5 outline-none data-highlighted:bg-fd-accent data-highlighted:text-fd-accent-foreground";

interface ProviderItem {
  value: string;
  label: string;
}

function providerItems(protocol: Protocol): ProviderItem[] {
  return [
    ...providersFor(protocol).map((p) => ({ value: p.id, label: p.name })),
    {
      value: customProviderId,
      label:
        protocol === "anthropic"
          ? "Other Anthropic-compatible API"
          : "Other OpenAI-compatible API",
    },
  ];
}

function update(choice: ModelChoice, patch: Partial<ModelChoice>) {
  setModelChoice({ ...choice, ...patch });
}

function ProviderField({ choice }: { choice: ModelChoice }) {
  const id = useId();
  const items = providerItems(choice.protocol);
  const selected =
    items.find((item) => item.value === choice.provider) ?? items[0];
  return (
    <div className="flex flex-col gap-1.5">
      <label
        htmlFor={id}
        className="text-xs font-medium text-fd-muted-foreground"
      >
        Provider
      </label>
      <Combobox.Root
        items={items}
        value={selected}
        itemToStringLabel={(item: ProviderItem) => item.label}
        isItemEqualToValue={(a: ProviderItem, b: ProviderItem) =>
          a.value === b.value
        }
        onValueChange={(item: ProviderItem | null) => {
          if (!item) return;
          const known = providers.find((p) => p.id === item.value);
          update(choice, {
            provider: item.value,
            model: known?.defaultModel ?? "",
          });
        }}
      >
        <div className="relative">
          <Combobox.Input
            id={id}
            className={fieldClass}
            placeholder="Search providers"
          />
          <Combobox.Trigger
            aria-label="Show providers"
            className="absolute inset-y-0 right-0 flex items-center px-2 text-fd-muted-foreground"
          >
            <ChevronsUpDown className="size-4" />
          </Combobox.Trigger>
        </div>
        <Combobox.Portal>
          <Combobox.Positioner sideOffset={4} className="z-50">
            <Combobox.Popup className={popupClass}>
              <Combobox.Empty className="px-2 py-1.5 text-fd-muted-foreground">
                No provider matches.
              </Combobox.Empty>
              <Combobox.List>
                {(item: ProviderItem) => (
                  <Combobox.Item
                    key={item.value}
                    value={item}
                    className={itemClass}
                  >
                    <Combobox.ItemIndicator className="w-4">
                      <Check className="size-4" />
                    </Combobox.ItemIndicator>
                    <span className="ms-auto flex-1">{item.label}</span>
                  </Combobox.Item>
                )}
              </Combobox.List>
            </Combobox.Popup>
          </Combobox.Positioner>
        </Combobox.Portal>
      </Combobox.Root>
    </div>
  );
}

function ModelField({
  choice,
  provider,
}: {
  choice: ModelChoice;
  provider: ProviderOption;
}) {
  const id = useId();
  const models = modelsOf(provider.id);
  return (
    <div className="flex flex-col gap-1.5">
      <label
        htmlFor={id}
        className="text-xs font-medium text-fd-muted-foreground"
      >
        Model
      </label>
      <Autocomplete.Root
        items={models}
        value={choice.model}
        openOnInputClick
        onValueChange={(model: string) => update(choice, { model })}
      >
        <Autocomplete.Input
          id={id}
          className={fieldClass}
          placeholder={
            provider.defaultModel || "The model ID your provider uses"
          }
        />
        {models.length > 0 && (
          <Autocomplete.Portal>
            <Autocomplete.Positioner sideOffset={4} className="z-50">
              <Autocomplete.Popup className={popupClass}>
                <Autocomplete.Empty className="px-2 py-1.5 text-fd-muted-foreground">
                  Not in Borril's catalog. It will still work using default
                  limits.
                </Autocomplete.Empty>
                <Autocomplete.List>
                  {(model: string) => (
                    <Autocomplete.Item
                      key={model}
                      value={model}
                      className={itemClass}
                    >
                      <span className="font-mono text-xs">{model}</span>
                    </Autocomplete.Item>
                  )}
                </Autocomplete.List>
              </Autocomplete.Popup>
            </Autocomplete.Positioner>
          </Autocomplete.Portal>
        )}
      </Autocomplete.Root>
    </div>
  );
}

function TextField({
  label,
  value,
  placeholder,
  onChange,
}: {
  label: string;
  value: string;
  placeholder: string;
  onChange: (value: string) => void;
}) {
  const id = useId();
  return (
    <div className="flex flex-col gap-1.5">
      <label
        htmlFor={id}
        className="text-xs font-medium text-fd-muted-foreground"
      >
        {label}
      </label>
      <input
        id={id}
        className={fieldClass}
        value={value}
        placeholder={placeholder}
        spellCheck={false}
        onChange={(event) => onChange(event.target.value)}
      />
    </div>
  );
}

function catalogJson(provider: ProviderOption, model: string) {
  return JSON.stringify(
    {
      version: 1,
      providers: {
        [provider.id]: {
          name: provider.name === "Custom" ? provider.id : provider.name,
          api: provider.api,
          base_url: provider.baseUrl,
          api_key_env: provider.keyVar ? [provider.keyVar] : [],
          models: { [model]: {} },
        },
      },
    },
    null,
    2,
  );
}

function catalogToml(provider: ProviderOption, model: string) {
  const name = provider.name === "Custom" ? provider.id : provider.name;
  return [
    `[catalog.providers.${provider.id}]`,
    `name = ${JSON.stringify(name)}`,
    `api = "${provider.api}"`,
    `base_url = ${JSON.stringify(provider.baseUrl)}`,
    `api_key_env = [${provider.keyVar ? JSON.stringify(provider.keyVar) : ""}]`,
    "",
    `[catalog.providers.${provider.id}.models.${JSON.stringify(model)}]`,
  ].join("\n");
}

function Steps({ children }: { children: ReactNode }) {
  return (
    <ol className="flex flex-col gap-5 border-t pt-5 [counter-reset:step]">
      {children}
    </ol>
  );
}

function Step({ children }: { children: ReactNode }) {
  return (
    <li className="grid grid-cols-[1.5rem_minmax(0,1fr)] gap-x-3 [counter-increment:step] before:flex before:size-6 before:items-center before:justify-center before:rounded-full before:border before:bg-fd-secondary before:font-mono before:text-xs before:text-fd-muted-foreground before:content-[counter(step)]">
      <div className="flex flex-col gap-2 [&_figure]:my-0 [&_h4+p]:-mt-1.5 [&_h4]:text-sm [&_h4]:font-semibold [&_h4]:leading-6 [&_h4]:text-fd-foreground [&_p]:text-sm [&_p]:leading-relaxed [&_p]:text-fd-muted-foreground [&_p_a]:text-fd-foreground [&_p_a]:underline [&_p_a]:underline-offset-2 [&_p_code]:rounded [&_p_code]:border [&_p_code]:bg-fd-secondary [&_p_code]:px-1 [&_p_code]:py-0.5 [&_p_code]:font-mono [&_p_code]:text-[0.8125rem] [&_p_code]:text-fd-foreground">
        {children}
      </div>
    </li>
  );
}

function KeyStep({ provider }: { provider: ProviderOption }) {
  if (provider.keyVar) {
    return (
      <p>
        Create an API key
        {provider.keyUrl ? (
          <>
            {" "}
            in the{" "}
            <a href={provider.keyUrl} target="_blank" rel="noreferrer">
              {provider.name} console
            </a>
          </>
        ) : null}
        .
      </p>
    );
  }
  return (
    <p>
      Start the server and load a model. Borril expects it at{" "}
      <code>{provider.baseUrl}</code>.
    </p>
  );
}

function SdkSteps({ provider, model, reference }: Resolved) {
  const custom = !provider.builtin;
  const rust = useLanguage() === "rust";
  return (
    <Steps>
      <Step>
        <h4>Get access</h4>
        <KeyStep provider={provider} />
      </Step>
      <Step>
        <h4>{provider.keyVar ? "Set the key" : "Point Borril at it"}</h4>
        <p>Export it in the shell that runs your app:</p>
        <DynamicCodeBlock lang="bash" code={keyLine(provider)} />
      </Step>
      {custom ? (
        <Step>
          <h4>Describe the provider</h4>
          <p>
            {provider.name === "Custom" ? "Your provider" : provider.name} isn't
            in Borril's built-in catalog, so add a catalog file next to your
            app:
          </p>
          <DynamicCodeBlock
            lang="json"
            code={catalogJson(provider, model)}
            codeblock={{ title: "borril.models.json" }}
          />
          {rust ? (
            <p>
              Add <code>.models_file("borril.models.json")</code> before{" "}
              <code>.providers_from_catalog()</code>.
            </p>
          ) : (
            <>
              <p>Point the daemon at it before you start the app:</p>
              <DynamicCodeBlock
                lang="bash"
                code="export BORRIL_MODELS=borril.models.json"
              />
            </>
          )}
        </Step>
      ) : null}
      <Step>
        <h4>Use the model</h4>
        <p>
          Every example on this site now uses <code>{reference}</code>.
        </p>
      </Step>
    </Steps>
  );
}

function CliSteps({ provider, model, reference }: Resolved) {
  const custom = !provider.builtin;
  const config = [
    "[agent]",
    `model = ${JSON.stringify(reference)}`,
    ...(custom ? ["", catalogToml(provider, model)] : []),
  ].join("\n");
  const store =
    provider.keyVar || provider.urlVar ? (
      <Step>
        <h4>{provider.keyVar ? "Store the key" : "Store the URL"}</h4>
        <p>
          The <code>borril</code> CLI doesn't read keys from environment
          variables.{" "}
          {provider.keyVar
            ? "It reads your key from standard input and stores it in your OS keychain:"
            : "Store the server's address once:"}
        </p>
        <DynamicCodeBlock lang="bash" code={connectLine(provider)} />
      </Step>
    ) : null;
  const choose = (
    <Step>
      <h4>
        {custom ? "Describe the provider and the model" : "Choose the model"}
      </h4>
      <p>
        <code>borril agent</code> reads its model from your config file
        {custom
          ? `. Since ${provider.name === "Custom" ? "your provider" : provider.name} isn't in Borril's built-in catalog, define it there too`
          : ""}
        :
      </p>
      <DynamicCodeBlock
        lang="toml"
        code={config}
        codeblock={{ title: "~/.config/borril/borril.toml" }}
      />
      {custom ? (
        <p>
          <code>borril chat</code> and <code>borril run</code> only load a
          config file when <code>BORRIL_CONFIG</code> is set. Point it at this
          file and pass <code>--model {reference}</code> to use this provider
          there too.
        </p>
      ) : (
        <p>
          For <code>borril chat</code> and <code>borril run</code>, pass{" "}
          <code>--model {reference}</code>.
        </p>
      )}
    </Step>
  );
  return (
    <Steps>
      <Step>
        <h4>Get access</h4>
        <KeyStep provider={provider} />
      </Step>
      {custom ? choose : store}
      {custom ? store : choose}
    </Steps>
  );
}

interface Resolved {
  provider: ProviderOption;
  model: string;
  reference: string;
}

export function ModelSetup({
  surface = "sdk",
}: {
  surface?: "sdk" | "cli";
  children?: ReactNode;
}) {
  const choice = useModelChoice();
  const resolved = modelRef(choice);
  const { provider } = resolved;
  const isCustom = choice.provider === customProviderId;
  const radioName = useId();
  return (
    <div className="not-prose my-6 flex flex-col gap-4 rounded-xl border bg-fd-card p-4 text-sm sm:p-5">
      <fieldset className="flex w-fit gap-1 rounded-lg border bg-fd-secondary p-1">
        <legend className="sr-only">API</legend>
        {protocols.map((protocol) => (
          <label key={protocol.value} className="cursor-pointer">
            <input
              type="radio"
              name={radioName}
              value={protocol.value}
              checked={choice.protocol === protocol.value}
              className="peer sr-only"
              onChange={() => {
                const first = providersFor(protocol.value)[0];
                setModelChoice({
                  ...defaultChoice,
                  custom: choice.custom,
                  protocol: protocol.value,
                  provider: first.id,
                  model: first.defaultModel,
                });
              }}
            />
            <span className="block whitespace-nowrap rounded-md px-2 py-1 text-xs font-medium sm:px-3 sm:text-sm text-fd-muted-foreground peer-checked:bg-fd-background peer-checked:text-fd-foreground peer-checked:shadow-sm peer-focus-visible:ring-2 peer-focus-visible:ring-fd-ring">
              {protocol.label}
            </span>
          </label>
        ))}
      </fieldset>
      <div className="grid gap-3 sm:grid-cols-2">
        <ProviderField choice={choice} />
        <ModelField choice={choice} provider={provider} />
      </div>
      {isCustom ? (
        <div className="grid gap-3 sm:grid-cols-3">
          <TextField
            label="Provider ID"
            value={choice.custom.id}
            placeholder="my_provider"
            onChange={(id) =>
              update(choice, {
                custom: {
                  ...choice.custom,
                  id: id.replace(/[^A-Za-z0-9_-]/g, ""),
                },
              })
            }
          />
          <TextField
            label="Base URL"
            value={choice.custom.baseUrl}
            placeholder={provider.baseUrl ?? ""}
            onChange={(baseUrl) =>
              update(choice, { custom: { ...choice.custom, baseUrl } })
            }
          />
          <TextField
            label="Key variable (blank for none)"
            value={choice.custom.keyVar}
            placeholder="MY_PROVIDER_API_KEY"
            onChange={(keyVar) =>
              update(choice, {
                custom: {
                  ...choice.custom,
                  keyVar: keyVar.toUpperCase().replace(/[^A-Z0-9_]/g, ""),
                },
              })
            }
          />
        </div>
      ) : null}
      {provider.modelsUrl ? (
        <p className="text-xs text-fd-muted-foreground">
          Model IDs are listed in{" "}
          <a
            href={provider.modelsUrl}
            target="_blank"
            rel="noreferrer"
            className="underline"
          >
            {provider.name.replace(/ \(local\)$/, "")}'s model list
          </a>
          .
        </p>
      ) : null}
      {surface === "cli" ? (
        <CliSteps {...resolved} />
      ) : (
        <SdkSteps {...resolved} />
      )}
    </div>
  );
}
