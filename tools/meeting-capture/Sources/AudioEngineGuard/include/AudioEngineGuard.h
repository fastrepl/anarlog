#import <AVFoundation/AVFoundation.h>

NS_ASSUME_NONNULL_BEGIN

FOUNDATION_EXPORT NSErrorDomain const AnarlogAudioEngineErrorDomain;

@interface AVAudioEngine (AnarlogGuarded)
- (nullable AVAudioInputNode *)anlg_inputNodeWithError:(NSError **)error
    NS_SWIFT_NAME(guardedInputNode());
- (BOOL)anlg_attachNode:(AVAudioNode *)node error:(NSError **)error
    NS_SWIFT_NAME(guardedAttach(_:));
- (BOOL)anlg_detachNode:(AVAudioNode *)node error:(NSError **)error
    NS_SWIFT_NAME(guardedDetach(_:));
- (BOOL)anlg_connect:(AVAudioNode *)node
                  to:(AVAudioNode *)target
              format:(nullable AVAudioFormat *)format
               error:(NSError **)error NS_SWIFT_NAME(guardedConnect(_:to:format:));
- (BOOL)anlg_startWithError:(NSError **)error NS_SWIFT_NAME(guardedStart());
- (BOOL)anlg_stopWithError:(NSError **)error NS_SWIFT_NAME(guardedStop());
@end

@interface AVAudioNode (AnarlogGuarded)
- (nullable AVAudioFormat *)anlg_outputFormatForBus:(AVAudioNodeBus)bus
                                              error:(NSError **)error
    NS_SWIFT_NAME(guardedOutputFormat(forBus:));
- (nullable AVAudioFormat *)anlg_inputFormatForBus:(AVAudioNodeBus)bus
                                             error:(NSError **)error
    NS_SWIFT_NAME(guardedInputFormat(forBus:));
- (BOOL)anlg_installTapOnBus:(AVAudioNodeBus)bus
                  bufferSize:(AVAudioFrameCount)bufferSize
                      format:(nullable AVAudioFormat *)format
                       block:(AVAudioNodeTapBlock)block
                       error:(NSError **)error
    NS_SWIFT_NAME(guardedInstallTap(onBus:bufferSize:format:block:));
- (BOOL)anlg_removeTapOnBus:(AVAudioNodeBus)bus error:(NSError **)error
    NS_SWIFT_NAME(guardedRemoveTap(onBus:));
@end

@interface AVAudioInputNode (AnarlogGuarded)
- (BOOL)anlg_setVoiceProcessing:(BOOL)enabled
                advancedDucking:(BOOL)advancedDucking
                          error:(NSError **)error
    NS_SWIFT_NAME(guardedSetVoiceProcessing(_:advancedDucking:));
- (BOOL)anlg_readVoiceProcessingDucking:
            (AVAudioVoiceProcessingOtherAudioDuckingConfiguration *)ducking
                                    agc:(BOOL *)agc
                                  error:(NSError **)error
    NS_SWIFT_NAME(guardedReadVoiceProcessing(ducking:agc:));
@end

NS_ASSUME_NONNULL_END
