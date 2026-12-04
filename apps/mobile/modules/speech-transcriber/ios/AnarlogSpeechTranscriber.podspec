Pod::Spec.new do |s|
  s.name           = 'AnarlogSpeechTranscriber'
  s.version        = '1.0.0'
  s.summary        = 'Transcribes Anarlog recordings on device with Apple SpeechTranscriber.'
  s.description    = 'Runs SpeechAnalyzer and SpeechTranscriber over finished recordings, manages the speech model assets, and keeps transcription running in a continued processing task.'
  s.author         = 'Anarlog'
  s.homepage       = 'https://anarlog.so'
  s.platform       = :ios, '16.4'
  s.source         = { git: '' }
  s.static_framework = true

  s.dependency 'ExpoModulesCore'
  s.frameworks = 'AVFoundation', 'BackgroundTasks', 'Speech'

  # Swift/Objective-C compatibility
  s.pod_target_xcconfig = {
    'DEFINES_MODULE' => 'YES',
  }

  s.source_files = "**/*.{h,m,mm,swift,hpp,cpp}"
end
