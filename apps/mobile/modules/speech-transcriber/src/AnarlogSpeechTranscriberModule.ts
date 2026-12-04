import { NativeModule, requireOptionalNativeModule } from "expo";

declare class AnarlogSpeechTranscriberModule extends NativeModule {
  isAvailable(): boolean;
  assetState(language: string): Promise<string>;
  downloadAssets(language: string): Promise<void>;
  transcribeFile(uri: string, language: string, job: string): Promise<string>;
  finishTranscription(job: string): void;
}

export default requireOptionalNativeModule<AnarlogSpeechTranscriberModule>(
  "AnarlogSpeechTranscriber",
);
