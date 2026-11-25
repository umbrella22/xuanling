import { LlmAdapter } from '@deepseek-ai/dsh-llm';

export const name = 'memory-assist-fixture-provider';
export const inject = ['llm'];

export function apply(ctx) {
  ctx.llm.registerAdapter(['memory-assist-fixture'], new class extends LlmAdapter {
    async listModels(provider) {
      return [{ provider, id: 'fixture', name: 'Memory Assist Fixture' }];
    }

    async *stream(options) {
      options.signal?.throwIfAborted();
      const prefix = 'XuanLing Memory reference data.';
      const references = options.messages.flatMap((message) => message.content
        .filter((block) => block.type === 'text' && block.text.startsWith(prefix))
        .map((block) => ({ role: message.role, data: JSON.parse(block.text.split('\n')[1]) })));
      const text = `MEMORY_ASSIST_FIXTURE ${JSON.stringify(references)}`;
      yield { type: 'block-start', index: 0, blockType: 'text' };
      yield { type: 'text-delta', index: 0, text };
      yield { type: 'block-end', index: 0, block: { type: 'text', text } };
      yield { type: 'finish', reason: { kind: 'stop' } };
    }
  });
}
