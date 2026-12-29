"""Un processus par tour ou exercice, dans la devbox de la session."""
import json
import os
import sys
from importlib.metadata import version

events = []
live = False


def emit(event):
    if live:
        print(json.dumps(event, ensure_ascii=False), file=stream, flush=True)
    else:
        events.append(event)


def command(text, code, output=""):
    if text:
        event = {"command": text[:4096], "exitCode": code}
        if live:
            event["output"] = str(output or "")[-6000:]
        emit(event)


def mini(key, url, ctx, task):
    import yaml
    from minisweagent import package_dir
    from minisweagent.agents.default import DefaultAgent
    from minisweagent.environments.local import LocalEnvironment
    from minisweagent.models.litellm_model import LitellmModel

    class Terminal(LocalEnvironment):
        def execute(self, action, *args, **kwargs):
            # La réponse finale est du texte, jamais du code à exécuter.
            text = action.get("command", "").strip()
            if live and text.startswith("ENGINEX_FINAL "):
                self._check_finished({"output": "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n" + text[14:],
                                      "returncode": 0})
            result = super().execute(action, *args, **kwargs)
            command(action.get("command"), result["returncode"], result.get("output"))
            return result

    config = yaml.safe_load((package_dir / "config/mini.yaml").read_text())["agent"]
    if live:
        config["instance_template"] = """{{task}}

Use bash to work in this session's directory when needed. To finish, call bash with
ENGINEX_FINAL followed by a space and your complete reply in the user's language.
EngineX displays this text directly without shell evaluation. For a question that
needs no commands, use ENGINEX_FINAL immediately. Never submit an empty answer."""
        config["system_template"] += " Finish with ENGINEX_FINAL and your answer in the bash tool."
    config["step_limit"] = 100
    model = LitellmModel(model_name="openai/enginex", context_window=ctx,
                         model_kwargs={"api_key": key, "api_base": url, "num_retries": 0},
                         cost_tracking="ignore_errors")
    result = DefaultAgent(model, Terminal(), **config).run(task)
    status = "finished" if result.get("exit_status") == "Submitted" else "incomplete"
    return version("mini-swe-agent"), status, result.get("submission", ""), False


def run_hands(conversation):
    conversation.run()
    retried = conversation.state.execution_status.value == "stuck"
    if retried:
        # run() réinitialise la détection de boucle seulement depuis STUCK.
        # Un nouveau message remettrait le SDK à IDLE avant cette reprise.
        conversation.run()
    return conversation.state.execution_status.value, retried


def hands(key, url, ctx, task):
    from openhands.sdk import LLM, Agent, Conversation, Tool
    from openhands.tools.terminal import TerminalTool
    from openhands.tools.file_editor import FileEditorTool

    answer = ""

    def observe(event):
        nonlocal answer
        if getattr(event, "tool_name", "") == "finish" and getattr(event, "action", None):
            answer = event.action.message
        msg = getattr(event, "llm_message", None)
        if msg is not None and msg.role == "assistant":
            answer = "".join(getattr(c, "text", "") for c in msg.content) or answer
        obs = getattr(event, "observation", None)
        if getattr(obs, "command", None) and hasattr(obs, "exit_code"):
            command(obs.command, obs.exit_code, getattr(obs, "text", ""))
        elif getattr(obs, "command", None) in ("create", "str_replace", "insert", "undo_edit"):
            emit({"edit": True, "path": str(getattr(obs, "path", ""))[:1000]})

    model = LLM(model="openai/enginex", api_key=key, base_url=url, usage_id="agent",
                max_input_tokens=ctx, native_tool_calling=True, num_retries=1)
    agent = Agent(llm=model, tools=[Tool(name=TerminalTool.name), Tool(name=FileEditorTool.name)])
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
        task = json.loads(sys.stdin.readline())["task"]
    else:
        task, = args
    key = os.environ.pop("ENGINEX_API_KEY")
    os.environ.update(LITELLM_LOCAL_MODEL_COST_MAP="True", MSWEA_SILENT_STARTUP="1",
                      OTEL_SDK_DISABLED="true", DO_NOT_TRACK="1")
    run = {"mini-swe-agent": mini, "openhands": hands}[name]
    ver, status, answer, retried = run(key, url, int(ctx), task)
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
