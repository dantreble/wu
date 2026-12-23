#include "Features/IModularFeatures.h"
#include "Modules/ModuleInterface.h"
#include "Modules/ModuleManager.h"
#include "WuSourceCodeAccessor.h"

class FWuSourceCodeAccessModule final : public IModuleInterface
{
public:
	virtual void StartupModule() override
	{
		Accessor.Startup();
		IModularFeatures::Get().RegisterModularFeature(TEXT("SourceCodeAccessor"), &Accessor);
	}

	virtual void ShutdownModule() override
	{
		IModularFeatures::Get().UnregisterModularFeature(TEXT("SourceCodeAccessor"), &Accessor);
		Accessor.Shutdown();
	}

private:
	FWuSourceCodeAccessor Accessor;
};

IMPLEMENT_MODULE(FWuSourceCodeAccessModule, WuSourceCodeAccess);
