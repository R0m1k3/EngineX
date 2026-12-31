"""Un processus par tour ou exercice, dans la devbox de la session."""
import json
import os
import re
import sys
import time
from importlib.metadata import version

events = []
live = False
# Plus long que la limite du relais d'EngineX (une heure) : sans flux, une longue
# réflexion ressemble à une panne, et les SDK abandonnent après 5 ou 10 minutes.
PATIENCE = 4200


def emit(event):
    if live:
        print(json.dumps(event, ensure_ascii=False), file=stream, flush=True)
    else:
        events.append(event)


def command(text, code, output="", start=None):
    if text:
        event = {"command": text[:4096], "exitCode": code}
        if live:
            event["output"] = str(output or "")[-6000:]
            if start is not None:
                event["ms"] = round((time.monotonic() - start) * 1000)
        emit(event)


# Appel d'outil resté en texte : le modèle voulait agir, pas répondre.
RAW_CALL = re.compile(r"\[TOOL_CALLS\]|<\|?tool_call|<function=|<invoke")
STOPS = {"Submitted": "finished", "LimitsExceeded": "limit", "RepeatedFormatError": "format"}
# Sortie brute, sans les échappements JSON du modèle fourni : ils coûtent des
# jetons et cassent les accents. Au milieu d'une longue sortie, rien d'utile.
OBSERVATION = """{% if output.exception_info %}<exception>{{output.exception_info}}</exception>
{% endif %}<returncode>{{output.returncode}}</returncode>
<output>
{% if output.output | length <= 10000 %}{{output.output}}{% else %}{{output.output[:5000]}}
[... {{output.output | length - 10000}} characters removed here: print only the part you need ...]
{{output.output[-5000:]}}{% endif %}</output>"""
REPEATED = """
[EngineX] This command already gave this exact result during this turn and nothing has changed since. Running it again
is useless: read this result, change your approach, or finish by saying what blocks you. To wait for a program, wait
longer in a single command."""
LIVE_TASK = """{{task}}

Reply to the last user message above. Use the bash tool to work in this session's directory when needed. Each
command runs in a new shell from that directory and is killed after 3 minutes: start servers and longer jobs in the
background, with nohup and a log file. To finish, write your complete reply in the user's language without calling
bash: that message ends your turn. Never announce an action without calling bash in the same message."""
LIVE_ERROR = """{% if finish_reason == "length" %}Your previous response was cut at the output limit. Be shorter.\
{% else %}{{ error }}{% endif %}
Call bash to act, or write your complete reply to the user as plain text to finish."""


def mini(key, url, ctx, task, compact=None):
    import litellm
    import yaml
    from minisweagent import package_dir
    from minisweagent.agents.default import DefaultAgent
    from minisweagent.environments.local import LocalEnvironment
    from minisweagent.exceptions import Submitted
    from minisweagent.models.litellm_model import LitellmModel

    class Terminal(LocalEnvironment):
        seen, repeats = set(), 0

        def execute(self, action, *args, **kwargs):
            start = time.monotonic()
            result = super().execute(action, *args, **kwargs)
            outcome = (action.get("command"), result["returncode"], result.get("output"))
            command(*outcome, start)
            self.repeats = self.repeats + 1 if outcome in self.seen else 0
            self.seen.add(outcome)
            if live and self.repeats >= 2:
                result["output"] = (result.get("output") or "") + REPEATED
            return result

    class Model(LitellmModel):
        # Une demande refusée le sera encore : seules les pannes passagères se répètent.
        abort_exceptions = [*LitellmModel.abort_exceptions, litellm.exceptions.BadRequestError]

        def _parse_actions(self, response):
            choice = response.choices[0]
            text = (choice.message.content or "").strip()
            if (live and text and not choice.message.tool_calls and choice.finish_reason == "stop"
                    and not RAW_CALL.search(text)):
                raise Submitted({"role": "exit", "content": text,
                                 "extra": {"exit_status": "Submitted", "submission": text}})
            return super()._parse_actions(response)

    config = yaml.safe_load((package_dir / "config/mini.yaml").read_text())
    agent, templates = config["agent"], {"observation_template": OBSERVATION,
                                         "format_error_template": config["model"]["format_error_template"]}
    if live:
        agent["instance_template"] = LIVE_TASK
        templates["format_error_template"] = LIVE_ERROR
    agent["step_limit"] = 250 if live else 100
    # Résumer avant que la réflexion et la réponse manquent de place.
    agent["context"] = {"threshold": min(compact / ctx, 0.9) if compact else 0.75}
    model = Model(model_name="openai/enginex", context_window=ctx,
                  model_kwargs={"api_key": key, "api_base": url, "num_retries": 0, "timeout": PATIENCE},
                  cost_tracking="ignore_errors", **templates)
    result = DefaultAgent(model, Terminal(timeout=180 if live else 30), **agent).run(task)
    status = STOPS.get(result.get("exit_status"), "incomplete")
    return version("mini-swe-agent"), status, result.get("submission", ""), False


def run_hands(conversation):
    conversation.run()
    retried = conversation.state.execution_status.value == "stuck"
    if retried:
        # run() réinitialise la détection de boucle seulement depuis STUCK.
        # Un nouveau message remettrait le SDK à IDLE avant cette reprise.
        conversation.run()
    return conversation.state.execution_status.value, retried


def hands(key, url, ctx, task, compact=None):
    from openhands.sdk import LLM, Agent, Conversation, Tool
    from openhands.sdk.context.condenser import LLMSummarizingCondenser
    from openhands.tools.terminal import TerminalTool
    from openhands.tools.file_editor import FileEditorTool

    answer, start = "", None

    def observe(event):
        nonlocal answer, start
        if getattr(event, "action", None):
            start = time.monotonic()
            if getattr(event, "tool_name", "") == "finish":
                answer = event.action.message
        msg = getattr(event, "llm_message", None)
        if msg is not None and msg.role == "assistant":
            answer = "".join(getattr(c, "text", "") for c in msg.content) or answer
        obs = getattr(event, "observation", None)
        if getattr(obs, "command", None) and hasattr(obs, "exit_code"):
            command(obs.command, obs.exit_code, getattr(obs, "text", ""), start)
        elif getattr(obs, "command", None) in ("create", "str_replace", "insert", "undo_edit"):
            emit({"edit": True, "path": str(getattr(obs, "path", ""))[:1000]})

    model = LLM(model="openai/enginex", api_key=key, base_url=url, usage_id="agent",
                max_input_tokens=ctx, native_tool_calling=True, num_retries=1, timeout=PATIENCE)
    # Sans résumé, un long travail s'arrête sur une erreur quand le contexte est plein.
    condenser = LLMSummarizingCondenser(llm=model.model_copy(update={"usage_id": "condenser"}),
                                        max_tokens=compact or ctx * 3 // 4)
    agent = Agent(llm=model, tools=[Tool(name=TerminalTool.name), Tool(name=FileEditorTool.name)],
                  condenser=condenser)
    conversation = Conversation(agent=agent, workspace=os.getcwd(), callbacks=[observe],
                                max_iteration_per_run=100)
    try:
        conversation.send_message(task)
        status, retried = run_hands(conversation)
    finally:
        conversation.close()
    return version("openhands-sdk"), status, answer, retried


def main():
    global live
    name, url, ctx, *args = sys.argv[1:]
    live = not args
    if live:
        emit({"ready": True})
        order = json.loads(sys.stdin.readline())
    else:
        order = {"task": args[0]}
    key = os.environ.pop("ENGINEX_API_KEY")
    os.environ.update(LITELLM_LOCAL_MODEL_COST_MAP="True", MSWEA_SILENT_STARTUP="1",
                      OTEL_SDK_DISABLED="true", DO_NOT_TRACK="1")
    run = {"mini-swe-agent": mini, "openhands": hands}[name]
    ver, status, answer, retried = run(key, url, int(ctx), order["task"], order.get("compact"))
    result = dict(ok=status == "finished", version=ver, status=status, retried=retried)
    if live:
        return dict(result, done=True, answer=(answer or "").strip()[:65536])
    return dict(result, harness=name, events=events)


if __name__ == "__main__":
    # Aucun journal des SDK dans le flux lu par le serveur.
    out = os.dup(1)
    with open(os.devnull, "w") as null:
        os.dup2(null.fileno(), 1)
        os.dup2(null.fileno(), 2)
    with os.fdopen(out, "w", encoding="utf-8") as stream:
        try:
            report = main()
        except Exception as exc:
            report = {"done": True, "error": type(exc).__name__}
        print(json.dumps(report, ensure_ascii=False), file=stream, flush=True)
