export type Row = Record<string, unknown>;

export type Unsubscribe = () => Promise<void>;

export type TransactionStatement = {
  sql: string;
  params: unknown[];
  expectedRowsAffected?: number;
};

export type TransactionClient = {
  executeTransaction(statements: TransactionStatement[]): Promise<number[]>;
};

export type LiveQueryClient = {
  execute<T = Row>(sql: string, params?: unknown[]): Promise<T[]>;
  subscribe<T = Row>(
    sql: string,
    params: unknown[],
    options: {
      onData: (rows: T[]) => void;
      onError?: (error: string) => void;
    },
  ): Promise<Unsubscribe>;
};
