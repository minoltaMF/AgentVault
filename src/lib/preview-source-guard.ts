/** Each opening/refresh owns one source revision, shared by pages and timeline. */
export type PreviewSourceRequest = { generation: number; expectedRevision: string | null };
export type RevisionedPreview<T> = { revision: string; data: T };

export class PreviewSourceGuard {
  private generation = 0;
  private revision: string | null = null;
  changed = false;

  reset(): void {
    this.generation += 1;
    this.revision = null;
    this.changed = false;
  }

  request(): PreviewSourceRequest {
    return { generation: this.generation, expectedRevision: this.revision };
  }

  isCurrent(request: PreviewSourceRequest): boolean {
    return !this.changed && request.generation === this.generation;
  }

  accept(request: PreviewSourceRequest, revision: string): boolean {
    if (!this.isCurrent(request)) return false;
    if (!revision) throw new Error("正文响应缺少来源版本，请升级服务后重试");
    if (this.revision !== null && this.revision !== revision) {
      throw new Error("[PREVIEW_SOURCE_CHANGED] 分页与时间线的来源版本不一致");
    }
    this.revision = revision;
    return true;
  }

  invalidate(): void {
    this.changed = true;
    this.generation += 1;
  }
}
