// The scenarios of "How it works", on two simulated 24 GB cards (23.5 GB usable each).
// step: [heading, explanation, command, GPU 0, GPU 1, waiting]
// job on a card: [name, GB, kind, note]; waiting job: [name, reason]
export const FULL = 23.5
const llm = (gb, note) => ['LLM server', gb, 'llm', note]
const whole = (name, kind) => [name, FULL, kind || '', 'whole card']
const mem = 'waiting for GPU memory', room = 'waiting for others to make room', behind = 'waiting behind an earlier request'

export const SCENARIOS = {
  'LLM server shrinks': [
    ['The LLM server has GPU 0 to itself', 'It holds 20 GB and is answering requests. A training job has GPU 1.', '# clients use the gate, not the server\nhttp://127.0.0.1:8090', [llm(20)], [whole('train')], []],
    ['You submit a 14 GB render', 'There is no room yet. The answers under way finish first, and new requests wait a moment.', 'vramd submit --name blender --vram 14G \\\n  -- blender -b scene.blend -a', [llm(20)], [whole('train')], [['blender', mem]]],
    ['Between two requests, the server shrinks', 'vramd tells it to shrink just far enough: to about 8.5 GB. Requests that arrive during the resize are held, not refused.', '# sent by vramd\nPOST /v1/vram', [llm(20, 'shrinking')], [whole('train')], [['blender', room]]],
    ['Both share the card', 'The render starts beside the smaller server, which keeps answering. Both run slower while they compute at the same time.', 'vramd status', [llm(8.5, 'shrunk'), ['blender', 14]], [whole('train')], []],
    ['The render ends', 'Nobody is waiting for the card, so the server grows back to full size by itself.', '# sent by vramd\nPOST /v1/vram', [llm(20)], [whole('train')], []],
  ],
  'A person needs the card': [
    ['The LLM server is loaded on GPU 0', 'This server cannot shrink, so it can only be stopped and started.', 'vramd status', [llm(20)], [], []],
    ['You want GPU 0, now', 'An interactive request does not wait for the server to go idle. Open requests finish first; new ones are held at the gate.', 'vramd run --class interactive --gpu 0 \\\n  -- blender scene.blend', [llm(20, 'finishing requests')], [], [['blender', room]]],
    ['The card is yours', 'The server has stopped. Its clients wait at the gate, for up to 300 s in the example config, and then get 503 with Retry-After.', 'vramd: granted cards [0]', [whole('blender', 'person')], [], [['LLM requests', 'held at the gate']]],
    ['You close Blender', 'The server loads again and the held requests go through. Its prompt cache is gone, so first answers are slower.', 'vramd status', [llm(20)], [], []],
  ],
  'Jobs share a card': [
    ['Two jobs that declare their size', 'Together they need 20 GB, so both go on GPU 0.', 'vramd submit --name blender --vram 8G -- …\nvramd submit --name comfyui --vram 12G -- …', [['blender', 8], ['comfyui', 12]], [], []],
    ['A 20 GB training job', 'It does not fit beside them, so it goes to GPU 1.', 'vramd submit --name train --vram 20G -- …', [['blender', 8], ['comfyui', 12]], [['train', 20]], []],
    ['One more, 6 GB', 'Both cards have 3.5 GB left, so it waits. vramd also keeps 512 MB of each card in reserve.', 'vramd submit --name whisper --vram 6G -- …\nvramd why 4\njob 4: queued, waiting for GPU memory', [['blender', 8], ['comfyui', 12]], [['train', 20]], [['whisper', mem]]],
    ['Blender finishes', 'whisper starts at once.', 'vramd status', [['comfyui', 12], ['whisper', 6]], [['train', 20]], []],
  ],
  'Short jobs fill gaps': [
    ['Two jobs with time limits', 'render may take 1 hour, encode 3 hours.', 'vramd submit --name render --time 1h -- …\nvramd submit --name encode --time 3h -- …', [whole('render')], [whole('encode')], []],
    ['A large job needs both cards', 'big-train gets a reservation for when both are free. Everything in its way has a time limit, so vramd can say when that is at the latest.', 'vramd submit --name big-train --gpus 2 \\\n  --time 8h -- …\nvramd why 3\nexpected to start in 3h 00m 28s', [whole('render')], [whole('encode')], [['big-train', mem]]],
    ['Two more jobs queue behind it', 'One is long, one is short. Neither has a card yet.', 'vramd submit --name long-job --time 6h -- …\nvramd submit --name quick-test --vram 4G \\\n  --time 20m -- …', [whole('render')], [whole('encode')], [['big-train', mem], ['long-job', behind], ['quick-test', behind]]],
    ['render ends early', 'quick-test ends long before encode does, so it may jump ahead. long-job would delay big-train, so it stays put.', 'vramd status', [['quick-test', 4]], [whole('encode')], [['big-train', mem], ['long-job', behind]]],
    ['encode ends', 'big-train gets both cards on time.', 'vramd status', [whole('big-train')], [whole('big-train')], [['long-job', behind]]],
  ],
  'Many tasks, then one': [
    ['Six tasks, two at a time', 'Each task finds its number in $VRAMD_ARRAY_INDEX.', "vramd submit --name frames \\\n  --array '0-5%2' --vram 4G -- ./render.sh", [['task 0', 4], ['task 1', 4]], [], [['tasks 2 to 5', 'waiting: array limit of 2 tasks']]],
    ['A job that must come last', 'merge needs no card. It waits until every task has succeeded.', 'vramd submit --name merge --after ok:1 \\\n  --no-gpu -- ./merge.sh', [['task 0', 4], ['task 1', 4]], [], [['tasks 2 to 5', 'waiting: array limit of 2 tasks'], ['merge', 'waiting for job 1']]],
    ['The last two tasks', 'As one ends, the next starts. To stop the whole array instead, cancel it with one command.', 'vramd wait 1 --array     # silent until all end\nvramd cancel 1 --array   # or stop them all', [['task 4', 4], ['task 5', 4]], [], [['merge', 'waiting for job 1']]],
    ['All six succeeded', 'merge runs on the CPU. Had a task failed, merge would fail too, with the reason “never runs”.', 'vramd history --limit 1\n   7  done      submit batch   alice  merge  exit 0', [], [], []],
  ],
  'Background job steps aside': [
    ['A job that does not mind being stopped', '--preemptible lets more important work stop it. --requeue queues it again afterwards. --grace gives it longer than the usual 30 seconds to save.', 'vramd submit --name bg --vram 20G --gpu 1 \\\n  --preemptible --requeue --grace 2m \\\n  -- ./train.sh', [], [['bg', 20]], []],
    ['You open the editor on GPU 1', 'bg gets SIGTERM and has up to 2 minutes to save its work. The card stays taken until it has left.', 'vramd run --class interactive --gpu 1 \\\n  -- UnrealEditor\nvramd: waiting for others to make room', [], [['bg', 20, '', 'saving']], [['UnrealEditor', room]]],
    ['The editor runs', 'bg is back in the queue.', 'vramd: granted cards [1]', [], [whole('UnrealEditor', 'person')], [['bg', mem]]],
    ['You close it', 'bg starts again from the beginning, or from its own checkpoint if it saved one.', 'vramd status', [], [['bg', 20]], []],
  ],
  'Emptying a card': [
    ['GPU 1 has to be looked at', 'It holds an LLM server and a render that nobody marked as preemptible.', 'vramd status', [], [llm(14), ['render', 8]], []],
    ['An admin drains it', 'With --preempt the server has to go too, once its open requests are done. The render may finish, and the command names it.', 'vramd drain 1 --preempt --reason "new fan"\njob 1 of alice (render) is left to finish', [], [llm(14, 'finishing requests'), ['render', 8]], []],
    ['The card is empty', 'Nothing new starts on it, also not after a restart. A job that asks for this card waits, and says why.', 'vramd status', [], [], [['bake', 'waiting: a GPU is drained'], ['LLM requests', 'held at the gate']]],
    ['Back in service', 'The server comes back only now, and waiting work can start again.', 'vramd undrain 1', [], [llm(14), ['bake', 6]], []],
  ],
}
